    use makepad_widgets_core::design_data::theme::theme_heap_set;
    use super::*;
    use crate::theme_builder::{all_suggestions_from, Harmony, COMBINATION_LABEL, OWN_LABEL};
    use crate::theme_combinations::COMBINATIONS;

    /// A sidebar the way one really comes out of the draw: entries of three
    /// different heights, a heading among them, and the whole run pushed up
    /// by a scroll so the first rows begin above the band -- the two rows
    /// scrolled out are clipped to nothing, which is how the list says "not
    /// drawn".
    fn scrolled_sidebar() -> Vec<(usize, Rect)> {
        let mut out = Vec::new();
        let mut y = 40.0;
        for (i, height) in [0.0, 0.0, 18.0, 24.0, 24.0, 40.0, 24.0, 24.0].into_iter().enumerate() {
            out.push((
                i,
                Rect { pos: dvec2(1129.0, y), size: dvec2(265.0, height) },
            ));
            y += height;
        }
        out
    }

    /// The row the panel answers with is the row the pointer is inside, and
    /// there is never a second one. Walked over the whole list: the first
    /// row that is actually drawn, the row straight after the heading, both
    /// sides of every boundary, and the last row -- because an off-by-one
    /// shows itself at a boundary and nowhere else.
    #[test]
    fn the_row_under_the_pointer_is_the_row_whose_rect_holds_it() {
        let rows = scrolled_sidebar();
        for (index, rect) in rows.iter().copied().filter(|(_, r)| r.size.y > 0.0) {
            for y in [rect.pos.y + 0.5, rect.pos.y + rect.size.y * 0.5, rect.pos.y + rect.size.y - 0.5] {
                let at = dvec2(rect.pos.x + 20.0, y);
                let hit = entry_under(&rows, at).map(|(index, _)| index);
                assert_eq!(hit, Some(index), "the pointer at {at:?} is inside row {index}");
                let holding = rows
                    .iter()
                    .filter(|(_, r)| r.size.y > 0.0 && r.contains(at))
                    .count();
                assert_eq!(holding, 1, "one row at a time wears it, at {at:?}");
            }
        }
        // Scrolled out above, and past the end below: neither is a row.
        assert!(entry_under(&rows, dvec2(1149.0, 20.0)).is_none());
        assert!(entry_under(&rows, dvec2(1149.0, 400.0)).is_none());
        // Beside the band, at the row's own height: not a row either.
        assert!(entry_under(&rows, dvec2(900.0, 60.0)).is_none());
    }

    /// The doc chip is a note ABOUT a row, so it is placed clear of that row
    /// and inside the band, wherever in the list the row is. It may lie over
    /// the row above -- a tooltip has to lie over something -- but never over
    /// the row it names, and never off the top of the window.
    #[test]
    fn the_doc_chip_sits_clear_of_the_row_it_explains() {
        let band = Rect { pos: dvec2(1120.0, 29.0), size: dvec2(280.0, 871.0) };
        for (_, row) in scrolled_sidebar().into_iter().filter(|(_, r)| r.size.y > 0.0) {
            for width in [60.0, 150.0, 400.0] {
                let chip = doc_chip_rect(row, band, width, 16.0);
                assert!(
                    chip.pos.y + chip.size.y <= row.pos.y,
                    "the chip for the row at {} ends at {}, inside the row it is about",
                    row.pos.y,
                    chip.pos.y + chip.size.y
                );
                assert!(chip.pos.y >= 0.0, "the chip is never off the top of the window");
                assert!(chip.pos.x >= band.pos.x, "the chip starts inside the band");
                assert_eq!(chip.size, dvec2(width, 16.0), "the chip is as wide as its words");
            }
        }
        // A row at the very top of the window: there is no room above it, so
        // the chip stops at the edge rather than walking off it.
        let top = Rect { pos: dvec2(1129.0, 4.0), size: dvec2(265.0, 24.0) };
        assert_eq!(doc_chip_rect(top, band, 150.0, 16.0).pos.y, 0.0);
        // Words wider than the band start at its left edge, not past it.
        let wide = doc_chip_rect(top, band, 900.0, 16.0);
        assert_eq!(wide.pos.x, band.pos.x);
    }

    /// The chip's words are drawn in a face this build carries. `draw_label`
    /// is a bare `DrawText`, and a bare one inherits the draw crate's own
    /// default family, whose single member is a font file that crate does not
    /// carry into an app: the family lays out nothing, the chip shows no
    /// words, and its plate -- sized from the character-count fallback kept
    /// for text that will not lay out -- spreads into a blank band over the
    /// row above the pointer. Read off the resolved template, so naming the
    /// face anywhere in the chain counts and dropping it fails here.
    #[test]
    fn the_doc_chip_is_drawn_in_a_face_this_build_carries() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let (chip, regular) = cx.with_vm(|vm| {
            let widgets = vm.module(LiveId::from_str("widgets"));
            let theme = vm.module(LiveId::from_str("theme"));
            let field = |vm: &mut crate::makepad_platform::ScriptVm, obj, name: &str| {
                vm.value(obj, LiveId::from_str(name)).as_object()
            };
            let chip = field(vm, widgets, "Tweaker")
                .and_then(|t| field(vm, t, "draw_label"))
                .and_then(|l| field(vm, l, "text_style"))
                .and_then(|s| field(vm, s, "font_family"));
            let regular = field(vm, theme, "font_regular")
                .and_then(|f| field(vm, f, "font_family"));
            (chip, regular)
        });
        assert!(regular.is_some(), "the theme has no regular face to compare against");
        assert!(chip.is_some(), "the doc chip names no face, so it draws no words");
        assert_eq!(chip, regular, "the doc chip is not in the app's own regular face");
    }

    #[test]
    fn the_theme_picker_offers_every_base_theme_and_every_sheet_the_library_ships() {
        let presets = theme_presets();
        // The base themes first, in the library's own order.
        for (slot, base) in crate::BaseTheme::ALL.into_iter().enumerate() {
            assert_eq!(presets[slot], ThemePreset::Base(base));
        }
        // Then every sheet of the catalogue, in its order -- read off the
        // catalogue, never written out here.
        let expect: Vec<ThemePreset> =
            crate::desktop_style::catalogue().into_iter().map(|entry| ThemePreset::Sheet(entry.id)).collect();
        assert_eq!(&presets[crate::BaseTheme::ALL.len()..], &expect[..]);
        // And every label says something.
        for preset in presets {
            assert!(!preset.label().trim().is_empty(), "{preset:?}");
        }
    }

    /// The picker's rows are the library's own two lists followed by the
    /// store's, and nothing else: the panel names no theme itself, so a base
    /// theme or a sheet added to the library turns up here without anybody
    /// remembering to come back for it.
    #[test]
    fn the_picker_lists_every_builtin_then_every_saved_theme() {
        let saved = vec!["my_sunset".to_string(), "studio".to_string()];
        let entries = theme_choices(&saved);
        let presets = theme_presets();
        assert_eq!(entries.len(), presets.len() + saved.len());
        // The built-ins first, in the library's order and unchanged.
        for (at, preset) in presets.iter().enumerate() {
            assert_eq!(entries[at], ThemeChoice::Builtin(*preset));
            assert_eq!(entries[at].label(), preset.label());
        }
        // Then the store's, in the order it gave them, labelled by name.
        for (at, name) in saved.iter().enumerate() {
            let entry = &entries[presets.len() + at];
            assert_eq!(*entry, ThemeChoice::Saved(name.clone()));
            assert_eq!(entry.label(), *name);
        }
        // An empty store is the built-ins alone -- never an empty picker.
        assert_eq!(theme_choices(&[]).len(), presets.len());
    }

    /// Not one built-in is deletable, whatever the picker shows for it. The
    /// panel offers `delete` only for a `ThemeChoice::Saved`, and this is the
    /// other half of that rule: every name the picker can be sitting on for a
    /// built-in row is one the store itself refuses to remove.
    #[test]
    fn no_row_the_library_ships_can_be_deleted() {
        for preset in theme_presets() {
            let name = match preset {
                ThemePreset::Base(base) => base.id().to_string(),
                ThemePreset::Sheet(id) => id.to_string(),
            };
            assert!(
                crate::theme_store::is_builtin(&name),
                "{name} is offered as a built-in but the store does not know it as one"
            );
            assert!(!crate::theme_store::can_delete(&name), "{name}");
        }
    }

    /// Every DSL spelling the Theme tab's head brings into the panel's own
    /// splash chunk, against the real widget module: the re-skinned dropdown
    /// with its own shader, the re-skinned popup and row, the panel's own
    /// text style, and the head that holds them. That chunk is evaluated
    /// once, when somebody first opens the panel, so nothing else here would
    /// catch a spelling the VM turns down.
    ///
    /// The re-skin is not decoration. `windows-2000` and `nextstep` each
    /// replace `mod.widgets.DropDown.draw_bg.pixel` wholesale, so a stock
    /// dropdown in this panel would be unreadable under either -- and it is
    /// the control that picks the theme, so it must stay readable under all
    /// of them.
    #[test]
    fn the_theme_head_and_its_reskinned_dropdown_evaluate() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            vm.capture_errors();
            let value = script_eval!(vm, {
                use mod.prelude.widgets.*

                let PanelFont = mod.text.TextStyle{
                    font_family: mod.text.FontFamily{
                        latin := mod.text.FontMember{
                            res: crate_resource("makepad_widgets:resources/IBMPlexSans-Text.ttf")
                            asc: -0.1
                            desc: 0.0
                        }
                    }
                    line_spacing: 1.2
                    font_size: 8.0
                }
                let PanelMenuItem = PopupMenuItem {
                    width: Fill
                    height: Fit
                    align: Align{x: 0.0 y: 0.5}
                    padding: Inset{left: 7 right: 7 top: 3 bottom: 3}
                    draw_text +: {
                        color: #xe6e6e6
                        color_hover: #xffffff
                        color_active: #xffffff
                        color_disabled: #x8c8c8c
                        text_style: PanelFont{}
                    }
                    draw_icon +: { color: #xe6e6e6 }
                    draw_bg +: {
                        border_size: 0.0
                        border_radius: 2.0
                        color: #x1a1a1a
                        color_hover: #x3a3a3a
                        color_active: #x334d80
                        color_disabled: #x1a1a1a
                        color_2: vec4(-1.0, -1.0, -1.0, -1.0)
                        color_2_hover: vec4(-1.0, -1.0, -1.0, -1.0)
                        color_2_active: vec4(-1.0, -1.0, -1.0, -1.0)
                        color_2_disabled: vec4(-1.0, -1.0, -1.0, -1.0)
                        border_color: vec4(0.0, 0.0, 0.0, 0.0)
                        border_color_hover: vec4(0.0, 0.0, 0.0, 0.0)
                        border_color_active: vec4(0.0, 0.0, 0.0, 0.0)
                        border_color_disabled: vec4(0.0, 0.0, 0.0, 0.0)
                        border_color_2: vec4(-1.0, -1.0, -1.0, -1.0)
                        mark_color: vec4(0.0, 0.0, 0.0, 0.0)
                        mark_color_active: vec4(0.0, 0.0, 0.0, 0.0)
                        mark_color_disabled: vec4(0.0, 0.0, 0.0, 0.0)
                        pixel: fn() {
                            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                            sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.border_radius)
                            sdf.fill(
                                self.color
                                    .mix(self.color_active, self.active)
                                    .mix(self.color_hover, self.hover)
                                    .mix(self.color_disabled, self.disabled)
                            )
                            return sdf.result
                        }
                    }
                }
                let PanelPopupMenu = PopupMenu {
                    width: 224.
                    height: Fit
                    flow: Down
                    padding: Inset{left: 3 right: 3 top: 3 bottom: 3}
                    menu_item: PanelMenuItem{}
                    draw_bg +: {
                        border_size: 1.0
                        border_radius: 3.0
                        color: #x1a1a1a
                        color_2: vec4(-1.0, -1.0, -1.0, -1.0)
                        border_color: #x545454
                        border_color_2: vec4(-1.0, -1.0, -1.0, -1.0)
                        pixel: fn() {
                            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                            sdf.box(
                                0.5
                                0.5
                                self.rect_size.x - 1.0
                                self.rect_size.y - 1.0
                                self.border_radius
                            )
                            sdf.fill_keep(self.color)
                            sdf.stroke(self.border_color, self.border_size)
                            return sdf.result
                        }
                    }
                }
                let PanelDropDown = DropDown {
                    width: Fill
                    height: 20
                    min_height: 0
                    align: Align{x: 0.0 y: 0.5}
                    padding: Inset{left: 6 right: 18 top: 2 bottom: 2}
                    margin: Inset{left: 0 right: 0 top: 0 bottom: 0}
                    popup_menu: PanelPopupMenu{}
                    draw_text +: {
                        color: #xe6e6e6
                        color_hover: #xffffff
                        color_focus: #xffffff
                        color_down: #xffffff
                        color_disabled: #x8c8c8c
                        text_style: PanelFont{}
                    }
                    draw_icon +: { color: #xe6e6e6 }
                    draw_bg +: {
                        border_size: 1.0
                        border_radius: 2.0
                        color_dither: 0.0
                        color: #x1d1d1d
                        color_hover: #x232323
                        color_focus: #x1d1d1d
                        color_down: #x161616
                        color_disabled: #x1d1d1d
                        color_2: vec4(-1.0, -1.0, -1.0, -1.0)
                        color_2_hover: vec4(-1.0, -1.0, -1.0, -1.0)
                        color_2_focus: vec4(-1.0, -1.0, -1.0, -1.0)
                        color_2_down: vec4(-1.0, -1.0, -1.0, -1.0)
                        color_2_disabled: vec4(-1.0, -1.0, -1.0, -1.0)
                        border_color: #x161616
                        border_color_hover: #x4a4a4a
                        border_color_focus: #x7aa2e8
                        border_color_down: #x161616
                        border_color_disabled: #x161616
                        border_color_2: vec4(-1.0, -1.0, -1.0, -1.0)
                        border_color_2_hover: vec4(-1.0, -1.0, -1.0, -1.0)
                        border_color_2_focus: vec4(-1.0, -1.0, -1.0, -1.0)
                        border_color_2_down: vec4(-1.0, -1.0, -1.0, -1.0)
                        border_color_2_disabled: vec4(-1.0, -1.0, -1.0, -1.0)
                        arrow_color: #xb4b4b4
                        arrow_color_hover: #xffffff
                        arrow_color_focus: #xffffff
                        arrow_color_down: #xffffff
                        arrow_color_disabled: #x8c8c8c
                        pixel: fn() {
                            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                            let c = vec2(self.rect_size.x - 10.0, self.rect_size.y * 0.5)
                            let sz = 2.5
                            sdf.move_to(c.x - sz, c.y - sz + 1.0)
                            sdf.line_to(c.x + sz, c.y - sz + 1.0)
                            sdf.line_to(c.x, c.y + sz * 0.25 + 1.0)
                            sdf.close_path()
                            sdf.fill_keep(
                                self.arrow_color
                                    .mix(self.arrow_color_focus, self.focus)
                                    .mix(self.arrow_color_hover, self.hover)
                                    .mix(self.arrow_color_down, self.down)
                                    .mix(self.arrow_color_disabled, self.disabled)
                            )
                            sdf.box(
                                self.border_size
                                self.border_size
                                self.rect_size.x - self.border_size * 2.
                                self.rect_size.y - self.border_size * 2.
                                self.border_radius
                            )
                            sdf.fill_keep(
                                self.color
                                    .mix(self.color_focus, self.focus)
                                    .mix(self.color_hover, self.hover)
                                    .mix(self.color_down, self.down * self.hover)
                                    .mix(self.color_disabled, self.disabled)
                            )
                            sdf.stroke(
                                self.border_color
                                    .mix(self.border_color_focus, self.focus)
                                    .mix(self.border_color_hover, self.hover)
                                    .mix(self.border_color_down, self.down * self.hover)
                                    .mix(self.border_color_disabled, self.disabled)
                                self.border_size
                            )
                            return sdf.result
                        }
                    }
                }
                View {
                    visible: false
                    width: Fill
                    height: Fit
                    flow: Down
                    spacing: 3
                    padding: Inset{left: 4 right: 4 top: 0 bottom: 3}
                    theme_pick := PanelDropDown {
                        width: Fill
                        height: 20
                    }
                    theme_save_row := View {
                        width: Fill
                        height: Fit
                        flow: Right
                        spacing: 3
                        align: Align{x: 0.0 y: 0.5}
                        theme_name := TextInput {
                            width: Fill
                            height: 20
                            empty_text: "name this theme"
                            draw_bg +: { border_radius: 2.0 }
                            draw_text +: { text_style +: { font_size: 8.0 } }
                        }
                        theme_save := Button {
                            width: Fit
                            height: 20
                            padding: Inset{left: 7 right: 7 top: 2 bottom: 2}
                            text: "save as"
                            draw_text +: { text_style +: { font_size: 7.5 } }
                        }
                        theme_delete := Button {
                            visible: false
                            width: Fit
                            height: 20
                            padding: Inset{left: 7 right: 7 top: 2 bottom: 2}
                            text: "delete"
                            draw_text +: { text_style +: { font_size: 7.5 } }
                        }
                    }
                    theme_msg := Label {
                        visible: false
                        width: Fill
                        text: ""
                        max_lines: 2
                    }
                }
            });
            assert!(value.as_object().is_some());
            assert!(vm.take_errors().is_empty());
        });
    }

    /// The panel's kit and the chunk that uses it have to agree by NAME, and
    /// the splash is a macro body no compiler checks: every id the Theme tab
    /// addresses from Rust is declared once in the splash, and the re-skinned
    /// dropdown really is what the picker is built from.
    /// Everything before `#[cfg(test)]`: the panel itself, without the tests
    /// that talk about it. A test looking for a spelling in the whole file
    /// finds its own words and passes on them.
    fn panel_source() -> &'static str {
        include_str!("tweaker.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("the file has a first half")
    }

    /// Everything about the mix's weight row that a sheet could move if the
    /// kit ever took one of its tokens off `theme.` instead of off `fab.`:
    /// the colour of each of its two words, and the height of the row they
    /// sit in. `None` anywhere means the template did not resolve, which the
    /// caller asserts against rather than comparing.
    fn fab_slider_stamp(cx: &mut Cx) -> (Option<u32>, Option<u32>, Option<f64>) {
        cx.with_vm(|vm| {
            let widgets = vm.module(LiveId::from_str("widgets"));
            let slider = vm.value(widgets, LiveId::from_str("FabSlider"))
                .as_object();
            let ink = |vm: &mut crate::makepad_platform::ScriptVm, layer: &str| -> Option<u32> {
                let layer = vm.value(slider?, LiveId::from_str(layer))
                    .as_object()?;
                vm.value(layer, LiveId::from_str("color")).as_color()
            };
            let label = ink(vm, "draw_label");
            let value = ink(vm, "draw_value");
            let height = slider.and_then(|slider| {
                let height = vm.value(slider, LiveId::from_str("height"));
                height.as_f64().or_else(|| height.as_f32().map(f64::from))
            });
            (label, value, height)
        })
    }

    /// Nothing a sheet sets reaches the panel.
    ///
    /// The panel is built from stock templates -- buttons, fields, check
    /// boxes, the picker and its list, scroll bars, lists and trees -- and a
    /// sheet moves every one of those: its token half before they register
    /// (the spacing rungs, the fonts, the corners), its widget half onto them
    /// afterwards (a face, a padding, an animator state). So the panel is
    /// built from the library as it stands without a sheet
    /// (`desktop_style::keep_stock`), and this holds it there: under a sheet
    /// that sets everything a sheet may on every stock template
    /// (`desktop_style::everything_sheet`), the whole sidebar as it resolves
    /// -- every template, control, draw object and nested part it holds or
    /// inherits, the lists' row templates and the pickers' popups with them
    /// -- reads line for line as it does with no sheet.
    ///
    /// It stands where three narrower guards stood, which read the leaves the
    /// shipped sheets set on `Button`, `TextInput` and `DropDown` and asked
    /// `PanelButton`, `PanelInput` and `PanelDropDown` to declare each, and a
    /// fourth that walked the faces alone. None of them said anything about
    /// the next sheet.
    #[test]
    fn nothing_a_sheet_sets_reaches_the_panel() {
        use crate::desktop_style::{everything_sheet, install, resolution, resolution_diff, uninstall};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let sidebar = Tweaker::sidebar_value(vm);
            let plain = resolution(vm, sidebar, "sidebar");
            assert!(plain.len() > 10_000, "only {} lines were read off the sidebar", plain.len());
            let sheet = everything_sheet(vm, &|_| false);
            install(vm, sheet);
            vm.capture_errors();
            vm.with_reload(crate::script_mod);
            let sidebar = Tweaker::sidebar_value(vm);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "the sidebar does not evaluate under the sheet: {errors:?}");
            let moved = resolution_diff(&plain, &resolution(vm, sidebar, "sidebar"), 20);
            assert!(moved.is_empty(), "a sheet reaches the panel at:\n{}", moved.join("\n"));
            uninstall(vm);
        });
    }

    /// The mix's weight row is the one control in the Theme tab that is not
    /// one of the panel's own hardened templates, and the splash CLAIMS its
    /// immunity rather than showing it: "its face is drawn from `mod.fab`
    /// throughout, so it needs no hardening against the sheets the way a
    /// stock control would". This is that claim, measured.
    ///
    /// Read off the resolved template and not off the source, so a token
    /// re-pointed at `theme.` anywhere in the chain -- the row, either of its
    /// two words, or the palette entry either of them names -- is caught by
    /// the value moving, however it is spelled.
    #[test]
    fn no_sheet_moves_the_mixs_weight_row() {
        use crate::desktop_style::{catalogue, install, uninstall, StyleSheet};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let own = fab_slider_stamp(&mut cx);
        assert!(
            own.0.is_some() && own.1.is_some() && own.2.is_some(),
            "the weight row did not resolve, so nothing below compares anything: {own:?}"
        );
        let bare = theme_color(&mut cx, "color_bg_app");
        for entry in catalogue() {
            cx.with_vm(|vm| {
                install(vm, StyleSheet::load(entry));
                vm.with_reload(crate::script_mod);
            });
            // The sheet is really on and really reached the module -- the
            // app's own ground moved -- so the row standing still below
            // is a row that was asked and answered, not a reading taken
            // off a module nothing happened to.
            assert_ne!(theme_color(&mut cx, "color_bg_app"), bare, "`{}` did not reach the theme at all", entry.id);
            assert_eq!(fab_slider_stamp(&mut cx), own, "`{}` moved the mix's weight row", entry.id);
        }
        // ...and taking the last sheet off leaves it where it started, which
        // is what says the readings above were being taken at all.
        cx.with_vm(|vm| {
            uninstall(vm);
            vm.with_reload(crate::script_mod);
        });
        assert_eq!(fab_slider_stamp(&mut cx), own);
    }

    /// The panel's own skin is a PALETTE of its own, and no theme the app
    /// wears reaches it.
    ///
    /// That immunity is the whole reason `mod.fab` exists, and it is what
    /// lets the panel be the tool a theme is diagnosed WITH: a panel that
    /// followed the theme under test would go unreadable at exactly the
    /// moment somebody needed to read it.
    ///
    /// Measured through `fab_palette_stamp`, which is the same reading the
    /// panel itself uses to decide whether to build its sidebar again -- so
    /// this also holds that the rebuild never fires when nothing moved, and
    /// the panel is built once however many themes come and go over it.
    ///
    /// Three sheets of three different minds about colour, and then the way
    /// back off one: a palette that survives Windows 2000 and Android in turn
    /// is not surviving them by accident.
    #[test]
    fn no_theme_the_app_wears_moves_the_panels_own_chrome() {
        use crate::desktop_style::{install, uninstall, DesktopStyle, StyleSheet};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let own = fab_palette_stamp(&mut cx);
        for style in [DesktopStyle::Macos, DesktopStyle::Windows2000, DesktopStyle::Android] {
            cx.with_vm(|vm| {
                install(vm, StyleSheet::load(style.sheet(false)));
                vm.with_reload(crate::script_mod);
            });
            assert_eq!(
                fab_palette_stamp(&mut cx),
                own,
                "the panel followed `{}`",
                style.id()
            );
        }
        // Coming off a sheet is a rebuild like any other, and the panel is
        // no more moved by that one than by the three before it.
        cx.with_vm(|vm| {
            uninstall(vm);
            vm.with_reload(crate::script_mod);
        });
        assert_eq!(fab_palette_stamp(&mut cx), own, "coming off a sheet left something behind");
    }

    /// The panel's own splash chunk, evaluated the way the panel evaluates
    /// it: by building a real Tweaker and asking it for its sidebar.
    ///
    /// That chunk is a macro body no compiler reads, it is a thousand lines
    /// long, and it is evaluated ONCE -- when somebody first opens the panel.
    /// A misspelling in it is a panel that comes up empty in front of
    /// whoever opened it, and nothing before this caught one.
    #[test]
    fn the_panels_own_splash_chunk_builds_a_sidebar_with_the_theme_row_in_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            vm.capture_errors();
        });
        let tweaker = cx.with_vm(|vm| {
            let widgets = vm.module(id!(widgets));
            let value = vm.value(widgets, LiveId::from_str("Tweaker"));
            WidgetRef::script_from_value(vm, value)
        });
        assert!(!tweaker.is_empty(), "the Tweaker built no widget");
        {
            let mut panel = tweaker.borrow_mut::<Tweaker>().expect("a Tweaker");
            panel.ensure_sidebar(&mut cx);
            let sidebar = panel.sidebar.clone().expect("the chunk built a sidebar");
            let errors = cx.with_vm(|vm| vm.take_errors());
            assert!(errors.is_empty(), "{errors:?}");
            // The Theme tab's head, down to the toggle beside the picker:
            // a row that evaluates but resolves to nothing is the same
            // broken panel as one that does not evaluate.
            let head = sidebar.child(live_id!(theme_head));
            assert!(!head.is_empty(), "the Theme tab has no head");
            let row = head.child(live_id!(theme_pick_row));
            assert!(!row.is_empty(), "the picker has no row");
            for id in [live_id!(theme_pick), live_id!(eq_fold)] {
                assert!(!row.child(id).is_empty(), "the picker row is missing a control");
            }
            // The mix section under it, built although it is folded: a
            // section that only comes into existence once somebody opens it
            // is a section nobody can open.
            let body = head.child(live_id!(eq_body));
            assert!(!body.is_empty(), "the mix section did not build");
            for id in [
                live_id!(eq_appearance_row),
                live_id!(eq_rows),
                live_id!(eq_read),
            ] {
                assert!(!body.child(id).is_empty(), "the mix section is missing a part");
            }
            let rows = body.child(live_id!(eq_rows));
            for id in EQ_ROW_IDS {
                let row = rows.child(id);
                assert!(!row.is_empty(), "the mix is missing a weight row");
                assert!(
                    !row.child(live_id!(eq_weight)).is_empty(),
                    "a weight row has no slider in it"
                );
            }
            // The filter field the panel is filtered with, while we are here.
            let input = sidebar
                .child(live_id!(filter_row))
                .child(live_id!(search))
                .child(live_id!(input));
            assert!(!input.is_empty(), "the filter row has no field");
        }
    }

    /// The room the window keeps back for the panel is the panel's whole
    /// band while it is up and docked, and nothing at all otherwise: an app
    /// whose panel is hidden, or floats over it, is laid out at its full
    /// width exactly as an app without a panel is.
    #[test]
    fn the_band_is_kept_back_only_while_the_panel_is_up_and_docked() {
        assert_eq!(band_reserve(false, 280.0), 0.0, "a hidden panel keeps nothing back");
        assert_eq!(band_reserve(false, 560.0), 0.0);
        if PANEL_FLOATS {
            assert_eq!(band_reserve(true, 280.0), 0.0, "a floating panel keeps nothing back");
        } else {
            assert_eq!(band_reserve(true, 280.0), 280.0);
            assert_eq!(band_reserve(true, 412.5), 412.5, "the splitter's width, to the fraction");
        }
    }

    /// The splitter follows the pointer inside its clamps, and a move that
    /// does not change the width asks for nothing -- not even the relayout.
    #[test]
    fn a_splitter_move_changes_the_width_only_when_it_moves_it() {
        // The band's right edge is the window's; the width is what lies
        // between it and the pointer.
        assert_eq!(dragged_sidebar_width(280.0, 1400.0, 1000.0), Some(400.0));
        assert_eq!(dragged_sidebar_width(400.0, 1400.0, 1000.0), None, "the same width again");
        assert_eq!(dragged_sidebar_width(280.0, 1400.0, 1300.0), Some(180.0), "the narrow clamp");
        assert_eq!(dragged_sidebar_width(180.0, 1400.0, 1390.0), None, "past the clamp moves nothing");
        assert_eq!(dragged_sidebar_width(280.0, 1400.0, 100.0), Some(560.0), "the wide clamp");
    }

    /// The panel's two destructive commands read the confirm the same way,
    /// and both let it lapse. Read off the source, because the defect was
    /// that one of them did not ask at all.
    #[test]
    fn the_theme_tab_asks_before_it_deletes_and_forgets_when_it_is_left() {
        let src = panel_source();
        let del = src
            .split("fn delete_saved_theme(&mut self, cx: &mut Cx) {")
            .nth(1)
            .expect("the panel deletes saved themes");
        let del = &del[..del.find("\n    /// What the store said").expect("the function ends")];
        // The question is asked before the store is ever called.
        let asks = del.find("pending_delete()").expect("delete asks first");
        let does = del.find("theme_store::delete_in(").expect("delete deletes");
        assert!(asks < does, "the delete happens before the question is asked");
        // A refused delete re-reads the folder, or the row it could not
        // remove stays in the picker with a live delete button on it.
        let failed = del.find("Err(error)").expect("a delete can fail");
        assert!(
            del[failed..].contains("self.refresh_saved_themes();"),
            "a failed delete leaves the list as it was"
        );
        // Entering the tab drops the last note and the standing question.
        // One-line anchors on purpose: this file is CRLF and `include_str!`
        // hands it over byte for byte, so an anchor spanning a line break
        // would never match.
        let enter = src
            .split("// ...and the moment to drop what the tab last said.")
            .nth(1)
            .expect("entering the tab drops what it last said");
        let enter = &enter[..600.min(enter.len())];
        assert!(enter.contains("self.theme_msg.clear();"), "a stale note survives the tab");
        assert!(enter.contains("self.theme_confirm = None;"), "a stale question survives the tab");
    }

    #[test]
    fn a_size_row_reads_as_one_value_however_it_was_spelled() {
        assert_eq!(
            parse_size_text("Size.Fill{weight: 100 basis: FitBound.Abs(0) shrink: 0}"),
            SizeText::Fill(FillText::plain())
        );
        assert_eq!(parse_size_text("Fill"), SizeText::Fill(FillText::plain()));
        assert_eq!(
            parse_size_text("Size.Fill{weight: 2 shrink: 1}"),
            SizeText::Fill(FillText { weight: 2.0, shrink: 1.0, ..FillText::plain() })
        );
        assert_eq!(parse_size_text("Size.Fit{}"), SizeText::Fit);
        assert_eq!(parse_size_text("Fit"), SizeText::Fit);
        assert_eq!(parse_size_text("Size.Fixed(200)"), SizeText::Fixed(200.0));
        assert_eq!(parse_size_text("200"), SizeText::Fixed(200.0));
        assert_eq!(parse_size_text("24px"), SizeText::Fixed(24.0));
        assert_eq!(parse_size_text("\"50%\""), SizeText::Rel("50%".into()));
        assert_eq!(parse_size_text("25vw"), SizeText::Rel("25vw".into()));
        assert_eq!(parse_size_text("25VW"), SizeText::Rel("25vw".into()));
        assert_eq!(parse_size_text("calc(100% - 20px)"), SizeText::Expr("calc(100% - 20px)".into()));
        assert_eq!(parse_size_text(""), SizeText::Fit);
        // Half-typed: not a size yet, so never a size of nothing.
        assert_eq!(parse_size_text("Fixed("), SizeText::Fit);
        assert_eq!(parse_size_text("Fixed(abc)"), SizeText::Fit);
        assert_eq!(parse_size_text("calc("), SizeText::Fit);
        assert_eq!(parse_size_text("clamp(200px, 50%"), SizeText::Fit);
    }

    #[test]
    fn a_fill_keeps_every_field_it_had_and_writes_back_whole() {
        let fill = parse_fill_text("Size.Fill{weight: 2 basis: 25% shrink: 1 min: 48 max: 200}");
        assert_eq!(fill.basis, "25%");
        assert_eq!(fill.min, Some(48.0));
        assert_eq!(
            fill.chunk("width"),
            "width: Size.Fill{weight: 2 basis: \"25%\" shrink: 1 min: 48 max: 200}"
        );
        let plain = parse_fill_text("Size.Fill{weight: 100 basis: FitBound.Abs(0) shrink: 0}");
        assert_eq!(plain.chunk("height"), "height: Size.Fill{weight: 100 basis: 0 shrink: 0}");
        let expr = parse_fill_text("Size.Fill{weight: 1 basis: \"calc(100% - 20px)\" shrink: 0}");
        assert_eq!(expr.basis, "calc(100% - 20px)");
        assert_eq!(expr.chunk("width"), "width: Size.Fill{weight: 1 basis: \"calc(100% - 20px)\" shrink: 0}");
        assert_eq!(parse_fill_text("Fill").chunk("width"), "width: Size.Fill{weight: 100 basis: 0 shrink: 0}");
    }

    #[test]
    fn a_bound_or_an_aspect_is_set_by_its_text_and_cleared_by_none() {
        assert_eq!(bound_text("FitBound.Abs(120)"), "120");
        assert_eq!(bound_text("50%"), "50%");
        assert_eq!(bound_text("\"calc(100% - 20px)\""), "calc(100% - 20px)");
        assert_eq!(bound_text("null"), "");
        assert_eq!(bound_chunk("min_width", "calc("), None);
        assert_eq!(bound_chunk("min_width", "120").as_deref(), Some("min_width: 120"));
        assert_eq!(bound_chunk("max_width", "50%").as_deref(), Some("max_width: \"50%\""));
        assert_eq!(bound_chunk("max_height", "clamp(200px, 50%, 600px)").as_deref(), Some("max_height: \"clamp(200px, 50%, 600px)\""));
        assert_eq!(bound_chunk("min_height", "").as_deref(), Some("min_height: nil"));
        assert_eq!(bound_chunk("min_height", "none").as_deref(), Some("min_height: nil"));
        assert_eq!(bound_chunk("min_height", "Fill"), None);
        assert_eq!(bound_chunk("min_height", "12p"), None);
        assert_eq!(aspect_chunk("1.5").as_deref(), Some("aspect: 1.5"));
        assert_eq!(aspect_chunk("16:9").as_deref(), Some("aspect: 1.7778"));
        assert_eq!(aspect_chunk("3/2").as_deref(), Some("aspect: 1.5"));
        assert_eq!(aspect_chunk("").as_deref(), Some("aspect: nil"));
        assert_eq!(aspect_chunk("3:"), None);
        assert_eq!(aspect_chunk("3:0"), None);
        assert_eq!(aspect_chunk("wide"), None);
    }

    #[test]
    fn a_container_name_is_an_id_and_a_position_is_a_pair() {
        assert_eq!(container_chunk("side").as_deref(), Some("container_id: @side"));
        assert_eq!(container_chunk("@side_2").as_deref(), Some("container_id: @side_2"));
        assert_eq!(container_chunk("2side"), None);
        assert_eq!(container_chunk("side bar"), None);
        assert_eq!(container_chunk(""), None);
        assert_eq!(parse_vec2_text("vec2f(10 20)"), Some((10.0, 20.0)));
        assert_eq!(parse_vec2_text("vec2(10, 20.5)"), Some((10.0, 20.5)));
        assert_eq!(parse_vec2_text("null"), None);
    }

    #[test]
    fn grid_tracks_read_as_css_and_write_back_as_a_list() {
        let printed = "[\"70px\" \"20%\" \"minmax(60px, 1fr)\" \"repeat(2, minmax(50px, 1fr))\"]";
        assert_eq!(quoted_list_text(printed, " "), "70px 20% minmax(60px, 1fr) repeat(2, minmax(50px, 1fr))");
        assert_eq!(quoted_list_text("[]", " "), "");
        assert_eq!(quoted_list_text("[\"hero hero . . .\" \". . . . .\"]", " / "), "hero hero . . . / . . . . .");
        assert_eq!(
            split_tracks("70px 20% minmax(60px, 1fr) repeat(2, minmax(50px, 1fr))"),
            vec!["70px", "20%", "minmax(60px, 1fr)", "repeat(2, minmax(50px, 1fr))"]
        );
        assert_eq!(
            tracks_chunk("columns", "70px 20% minmax(60px, 1fr) repeat(auto-fill, minmax(50px, 1fr))").as_deref(),
            Some("columns: [\"70px\" \"20%\" \"minmax(60px, 1fr)\" \"repeat(auto-fill, minmax(50px, 1fr))\"]")
        );
        assert_eq!(tracks_chunk("rows", "48 1fr").as_deref(), Some("rows: [\"48\" \"1fr\"]"));
        assert_eq!(tracks_chunk("rows", "").as_deref(), Some("rows: []"));
        assert_eq!(tracks_chunk("rows", "1f"), None);
        assert_eq!(tracks_chunk("rows", "minmax(60px"), None);
        assert_eq!(tracks_chunk("rows", "repeat(2, 50px)"), None);
        assert_eq!(tracks_chunk("rows", "calc(100% - 20px)").as_deref(), Some("rows: [\"calc(100% - 20px)\"]"));
        assert!(track_ok("minmax(min(10px, 5%), 1fr)"));
        assert!(track_ok("repeat(2, minmax(clamp(1px, 5%, 10px), 1fr))"));
        assert!(!track_ok("minmax(10px, 5%, 1fr)"));
        assert_eq!(areas_chunk("hero hero . / . . .").as_deref(), Some("areas: [\"hero hero .\" \". . .\"]"));
        assert_eq!(areas_chunk("").as_deref(), Some("areas: []"));
        assert_eq!(areas_chunk("hero hero . / . ."), None);
    }

    #[test]
    fn a_cell_that_says_nothing_is_no_cell() {
        assert_eq!(CellText::default().chunk(), "cell: nil");
        let placed = CellText { col: 4, row: 1, col_span: 0, row_span: 0, area: String::new() };
        assert_eq!(placed.chunk(), "cell: CellPlacement{col: 4 row: 1 col_span: 0 row_span: 0 area: nil}");
        let named = CellText { area: "hero".to_string(), ..CellText::default() };
        assert_eq!(named.chunk(), "cell: CellPlacement{col: 0 row: 0 col_span: 0 row_span: 0 area: @hero}");
    }

    #[test]
    fn a_flow_row_reads_as_one_value_and_writes_back_whole() {
        let printed = parse_flow_text("Flow.Right{row_align: RowAlign.Top wrap: true}");
        assert_eq!(printed, FlowText { dir: FlowDir::Right, wrap: true, row_align: RowAlignText::Top });
        assert!(printed.wraps());
        assert_eq!(printed.chunk(), "flow: Flow.Right{wrap: true row_align: RowAlign.Top}");
        let centred = parse_flow_text("Flow.Right{wrap: true, row_align: RowAlign.Center}");
        assert_eq!(centred.row_align, RowAlignText::Center);
        assert_eq!(parse_flow_text("Flow.Down").dir, FlowDir::Down);
        assert_eq!(parse_flow_text("Down").chunk(), "flow: Flow.Down");
        assert_eq!(parse_flow_text("Overlay").chunk(), "flow: Flow.Overlay");
        assert_eq!(parse_flow_text("Right").chunk(), "flow: Flow.Right{wrap: false row_align: RowAlign.Top}");
        assert_eq!(parse_flow_text("RightWrap").wraps(), true);
        assert_eq!(parse_flow_text("").dir, FlowDir::Down);
        // Going Down keeps the wrap for the way back; wrap on a Down flow
        // makes it a wrapping Right one; a row alignment implies Right.
        let down = printed.with_dir(FlowDir::Down);
        assert_eq!(down.chunk(), "flow: Flow.Down");
        assert!(!down.wraps());
        assert!(down.toggled_wrap().wraps());
        assert_eq!(down.with_dir(FlowDir::Right).wraps(), true);
        assert!(!printed.toggled_wrap().wraps());
        assert_eq!(
            parse_flow_text("Down").with_row_align(RowAlignText::Bottom).chunk(),
            "flow: Flow.Right{wrap: false row_align: RowAlign.Bottom}"
        );
    }

    #[test]
    fn what_is_typed_into_a_size_field_becomes_the_chunk_the_engine_accepts() {
        assert_eq!(parse_size_text("\"50%\""), SizeText::Rel("50%".into()));
        assert_eq!(size_chunk("width", "fill").as_deref(), Some("width: Fill"));
        assert_eq!(size_chunk("width", "Fit").as_deref(), Some("width: Fit"));
        assert_eq!(size_chunk("width", "200").as_deref(), Some("width: 200"));
        assert_eq!(size_chunk("height", "24px").as_deref(), Some("height: 24"));
        assert_eq!(size_chunk("width", "50%").as_deref(), Some("width: \"50%\""));
        assert_eq!(size_chunk("width", "clamp(200px, 50%, 600px)").as_deref(), Some("width: \"clamp(200px, 50%, 600px)\""));
        // A Fill with fields still sets Fill; the weight gets its own field.
        assert_eq!(size_chunk("width", "Fill{weight: 2}").as_deref(), Some("width: Fill"));
        // Half a word on its way to being one is not sent.
        assert_eq!(size_chunk("width", "12p"), None);
        assert_eq!(size_chunk("width", "fi"), None);
        assert_eq!(size_chunk("width", "Fixed("), None);
        assert_eq!(size_chunk("width", "calc(100%"), None);
        assert_eq!(size_chunk("width", "25VW").as_deref(), Some("width: \"25vw\""));
    }


    #[test]
    fn a_mention_lands_after_the_at_that_armed_it() {
        assert_eq!(insert_mention("look at @", "/a/b/c"), "look at @/a/b/c");
        // Typed on mid-sentence: the name goes where the @ is, not at the end.
        assert_eq!(insert_mention("@ is too wide", "./b"), "@./b is too wide");
        // The last @ wins — an earlier mention is left alone.
        assert_eq!(insert_mention("@/x/y and @", "../w"), "@/x/y and @../w");
        // The arming @ was deleted mid-pick: append rather than lose the click.
        assert_eq!(insert_mention("align these", "/a/b"), "align these @/a/b");
        assert_eq!(insert_mention("", "/a/b"), "@/a/b");
    }


    #[test]
    fn mentions_are_read_back_out_of_the_note_text() {
        let base = "/root/a/b";
        assert_eq!(
            note_mentions(base, "match @/a/b/c to @/d/e, please"),
            vec!["/a/b/c".to_string(), "/d/e".to_string()]
        );
        // A sentence-ending dot is punctuation, not part of the reference.
        assert_eq!(note_mentions(base, "like @/a/b."), vec!["/a/b".to_string()]);
        // The same widget twice is one reference.
        assert_eq!(
            note_mentions(base, "@/a/b and @/a/b"),
            vec!["/a/b".to_string()]
        );
        // A bare @ (armed, never picked) names nothing.
        assert!(note_mentions(base, "waiting on @").is_empty());
        assert!(note_mentions(base, "no mentions here").is_empty());
        // What the card SHOWS is relative; what comes back out is absolute,
        // because a reference read elsewhere has no "here" to be relative to.
        assert_eq!(
            note_mentions(base, "inside @./x"),
            vec!["/root/a/b/x".to_string()]
        );
        assert_eq!(
            note_mentions(base, "next to @../c"),
            vec!["/root/a/c".to_string()]
        );
    }

    #[test]
    fn a_relative_mention_reads_like_a_url() {
        // One notation for the whole scheme: `/` is the hierarchy, `./` the
        // noted widget, `../` its parent.
        let base = "/dock/tab/View.1/View.2/Label.1";
        // Inside the noted widget.
        assert_eq!(
            relative_path(base, "/dock/tab/View.1/View.2/Label.1/child").as_deref(),
            Some("./child")
        );
        // A sibling: up to the parent, then down.
        assert_eq!(
            relative_path(base, "/dock/tab/View.1/View.2/Label.3").as_deref(),
            Some("../Label.3")
        );
        // One level further out.
        assert_eq!(
            relative_path(base, "/dock/tab/View.1/Button").as_deref(),
            Some("../../Button")
        );
        // An ancestor gets no relative form: `../` alone names it but says
        // nothing about WHAT it is.
        assert!(relative_path(base, "/dock/tab/View.1/View.2").is_none());
        // Nothing in common: there is no honest relative form.
        assert!(relative_path("/a/b", "/x/y").is_none());
    }

    #[test]
    fn a_relative_mention_round_trips_to_the_same_widget() {
        let base = "/dock/tab/View.1/View.2/Label.1";
        for target in [
            "/dock/tab/View.1/View.2/Label.1/child",
            "/dock/tab/View.1/View.2/Label.3",
            "/dock/tab/View.1/Button",
            "/dock/other/Label.1",
        ] {
            let rel = relative_path(base, target).expect("shares a root");
            assert_eq!(absolute_mention(base, &rel), target, "{rel} did not round-trip");
        }
        // An absolute reference is left as it is, leading slash or not.
        assert_eq!(absolute_mention("/a/b", "/x/y/z"), "/x/y/z");
        assert_eq!(absolute_mention("/a/b", "x/y/z"), "/x/y/z");
    }

    #[test]
    fn the_store_reads_both_its_own_shape_and_the_one_before_it() {
        // The current shape: path, notes, rules.
        let now = note_store_parse("# header
Root/Button_1	too tight	keep it 44 high
");
        assert_eq!(now.len(), 1);
        assert_eq!(now[0].path, "Root/Button_1");
        assert_eq!(now[0].text, "too tight");
        assert_eq!(now[0].rules, "keep it 44 high");

        // A file written before rules existed: two columns, no third.
        let two = note_store_parse("Root/Label_2	just a note
");
        assert_eq!(two.len(), 1);
        assert_eq!(two[0].text, "just a note");
        assert!(two[0].rules.is_empty());

        // The shape the note CARD wrote: four columns of geometry it no
        // longer has anything to describe, with the text in column five.
        // The text has to survive; the geometry is dropped.
        let old = note_store_parse("Root/View_3	8	-108	230	96	the old card said this
");
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].path, "Root/View_3");
        assert_eq!(old[0].text, "the old card said this");
        assert!(old[0].rules.is_empty());

        // Newlines survive the round trip through a one-line-per-note file.
        let round = note_store_parse(&format!(
            "p	{}	{}
",
            note_store_escape("line one
line two"),
            note_store_escape("rule	with a tab")
        ));
        assert_eq!(round[0].text, "line one
line two");
        assert_eq!(round[0].rules, "rule	with a tab");
    }

    #[test]
    fn note_store_escapes_survive_a_round_trip() {
        // The store is one tab-separated line per note, so a note carrying
        // newlines, tabs or backslashes has to come back exactly as typed.
        for text in [
            "tighten the line spacing",
            "line one\nline two\n\nline four",
            "a\tb\\c\\nnot-a-newline",
            "",
        ] {
            let round = note_store_unescape(&note_store_escape(text));
            assert_eq!(round, text, "{text:?} did not survive");
        }
        // Nothing escaped may carry the separators themselves.
        let escaped = note_store_escape("a\tb\nc");
        assert!(!escaped.contains('\t') && !escaped.contains('\n'), "{escaped:?}");
    }

    fn entry(seq: u64, path: &str, prop: &str, old: &str, new: &str) -> TweakDiffEntry {
        TweakDiffEntry {
            origin: String::new(),
            siblings: 0,
            scope: "this".to_string(),
            seq,
            path: path.to_string(),
            prop: prop.to_string(),
            old: old.to_string(),
            new: new.to_string(),
        }
    }

    #[test]
    fn diff_coalescing_keeps_first_old_and_last_new() {
        let entries = vec![
            entry(1, "a.b", "padding.left", "4", "10"),
            entry(2, "a.b", "padding.left", "10", "16"),
            entry(3, "a.c", "color", "#ff0000ff", "#00ff00ff"),
            entry(4, "a.b", "padding.left", "16", "24"),
        ];
        let coalesced = coalesce_diff(&entries);
        assert_eq!(coalesced.len(), 2);
        assert_eq!(coalesced[0].path, "a.b");
        assert_eq!(coalesced[0].old, "4");
        assert_eq!(coalesced[0].new, "24");
        assert_eq!(coalesced[1].path, "a.c");
    }

    #[test]
    fn diff_coalescing_drops_churn_back_to_original() {
        let entries = vec![
            entry(1, "a.b", "height", "40", "60"),
            entry(2, "a.b", "height", "60", "40"),
            entry(3, "a.b", "width", "10", "20"),
        ];
        let coalesced = coalesce_diff(&entries);
        assert_eq!(coalesced.len(), 1);
        assert_eq!(coalesced[0].prop, "width");
    }

    #[test]
    fn json_strings_escape() {
        assert_eq!(json_str("a\"b\n"), "\"a\\\"b\\n\"");
    }


    #[test]
    fn a_vector_chunk_keeps_its_negative_components() {
        let vals: Vec<String> = [0.5, -1.0, 2.0].iter().map(|x| fmt_f64(*x)).collect();
        assert_eq!(vec_chunk("size", "vec3f", &vals), "size: vec3f(0.5, -1, 2)");
    }


    #[test]
    fn center_and_zoom_follow_the_lock() {
        let rest = ViewState { tree_isolate: false, isolate_uid: 0, center: false, zoom: 1.0 };
        // Nothing locked: the head row is off, and neither the button, the
        // field nor the wheel gets anywhere.
        assert!(!rest.rule().controls_enabled);
        assert_eq!(rest.center_toggled(), rest);
        assert_eq!(rest.zoom_set(3.0), rest);
        assert_eq!(rest.zoom_stepped(0.25), rest);
        // The toggle lit with nothing locked is no lock either.
        let unset = ViewState { tree_isolate: true, ..rest };
        assert!(!unset.rule().controls_enabled);
        assert_eq!(unset.center_toggled(), unset);
        // Locked on 7: live, and each control moves its own thing, zoom held
        // to 1..4 whichever way it arrives.
        let locked = ViewState { tree_isolate: true, isolate_uid: 7, ..rest };
        assert!(locked.rule().controls_enabled);
        assert!(locked.center_toggled().center);
        assert_eq!(locked.center_toggled().center_toggled(), locked);
        assert_eq!(locked.zoom_set(2.5).zoom, 2.5);
        assert_eq!(locked.zoom_set(9.0).zoom, 4.0);
        assert_eq!(locked.zoom_set(0.2).zoom, 1.0);
        assert_eq!(locked.zoom_stepped(0.25).zoom, 1.25);
        assert_eq!(locked.zoom_set(4.0).zoom_stepped(0.25).zoom, 4.0);
        assert_eq!(locked.zoom_stepped(-0.25).zoom, 1.0);
        // Centred and zoomed in, the target leaves the screen: the lock lets
        // go and the view rests — Center off, life size, head row off.
        // While it is shown, nothing moves; the Isolate button off is the
        // same rest; at rest already, nothing is asked.
        let held = locked.center_toggled().zoom_set(3.0);
        assert_eq!(held.settled(TargetPresence::Shown), held);
        for off in [TargetPresence::Gone, TargetPresence::NotDrawn, TargetPresence::FoldedShut] {
            assert_eq!(held.settled(off), rest);
            assert_eq!(
                held.settled(off).rule(),
                ViewFocusRule { controls_enabled: false, center: false, zoom: 1.0 }
            );
            assert_eq!(rest.settled(off), rest);
        }
        assert_eq!(held.rested(), rest);

        // Where the target stands. Drawn in its window's last frame and
        // showing: held.
        let shown = TargetSighting {
            in_tree: true,
            drawn_once: true,
            current: true,
            attached: true,
            shows: true,
            under_shut_fold: false,
        };
        assert_eq!(target_presence(shown), TargetPresence::Shown);
        // Dropped from the tree.
        let dropped = TargetSighting { in_tree: false, ..shown };
        assert_eq!(target_presence(dropped), TargetPresence::Gone);
        // Present but not drawn: its list was redrawn without it, or the
        // list hangs off no pass. Either lets go of a held view.
        let stale = TargetSighting { current: false, shows: false, ..shown };
        assert_eq!(target_presence(stale), TargetPresence::NotDrawn);
        assert_eq!(held.settled(target_presence(stale)), rest);
        let detached = TargetSighting { attached: false, ..shown };
        assert_eq!(target_presence(detached), TargetPresence::NotDrawn);
        assert_eq!(held.settled(target_presence(detached)), rest);
        // Present and drawn, but a closed fold has shut it away.
        let folded = TargetSighting { shows: false, under_shut_fold: true, ..shown };
        assert_eq!(target_presence(folded), TargetPresence::FoldedShut);
        assert_eq!(held.settled(target_presence(folded)), rest);
        // Drawn and clipped to nothing with no shut fold above: scrolled out
        // of a scrolling view, or a fold still closing. Held.
        let scrolled_out = TargetSighting { shows: false, ..shown };
        assert_eq!(target_presence(scrolled_out), TargetPresence::Shown);
        assert_eq!(held.settled(target_presence(scrolled_out)), held);
        // Showing under a shut fold is the fold's header: held.
        let header = TargetSighting { under_shut_fold: true, ..shown };
        assert_eq!(target_presence(header), TargetPresence::Shown);
        // Nothing drawn to judge by (read mid-draw, or no area of its own):
        // there is only the tree to go on.
        let unread = TargetSighting {
            drawn_once: false,
            current: false,
            attached: false,
            shows: false,
            ..shown
        };
        assert_eq!(target_presence(unread), TargetPresence::Shown);
        assert_eq!(target_presence(TargetSighting { in_tree: false, ..unread }), TargetPresence::Gone);
    }

    #[test]
    fn the_tree_leaves_out_the_inspector_and_what_is_inside_it() {
        fn row(uid: u64, depth: u32, has_children: bool) -> crate::widget_tree::FlatTreeRow {
            crate::widget_tree::FlatTreeRow {
                uid,
                name: format!("w{uid}"),
                ty: "View".to_string(),
                depth,
                has_children,
                inspector: false,
            }
        }
        fn inspector(uid: u64, depth: u32) -> crate::widget_tree::FlatTreeRow {
            crate::widget_tree::FlatTreeRow {
                name: "tweaker".to_string(),
                ty: "Tweaker".to_string(),
                inspector: true,
                ..row(uid, depth, true)
            }
        }
        let uids = |rows: &[crate::widget_tree::FlatTreeRow]| {
            rows.iter().map(|row| row.uid).collect::<Vec<_>>()
        };
        let has_children = |rows: &[crate::widget_tree::FlatTreeRow]| {
            rows.iter().map(|row| row.has_children).collect::<Vec<_>>()
        };
        // window(1) > body(2) > label(3); window > tweaker(4) > sidebar(5) >
        // tab(6); window > after(7) > deep(8): the branch after the panel
        // keeps its own depth-2 row.
        let rows = vec![
            row(1, 0, true),
            row(2, 1, true),
            row(3, 2, false),
            row(4, 1, true),
            row(5, 2, true),
            row(6, 3, false),
            row(7, 1, true),
            row(8, 2, false),
        ];
        let out = rows_without_inspectors(rows.clone(), 4, 5);
        assert_eq!(uids(&out), vec![1, 2, 3, 7, 8]);
        assert_eq!(has_children(&out), vec![true, true, false, true, false]);
        // The inspector borrowed while it reads: its own row says uid 0, and
        // the panel under it (5) is what finds it.
        let mut borrowed = rows.clone();
        borrowed[3].uid = 0;
        assert_eq!(uids(&rows_without_inspectors(borrowed, 4, 5)), vec![1, 2, 3, 7, 8]);
        // The panel as its parent's only child: the parent is a leaf now.
        let out = rows_without_inspectors(vec![row(1, 0, true), row(4, 1, true), row(5, 2, false)], 4, 5);
        assert_eq!(uids(&out), vec![1]);
        assert!(!out[0].has_children);
        // Not in the tree yet (the panel is built on first open): untouched.
        assert_eq!(uids(&rows_without_inspectors(rows.clone(), 99, 98)), uids(&rows));
        // 0 is never a key: a borrowed root row and no panel take nothing out.
        let mut unread = rows.clone();
        unread[0].uid = 0;
        assert_eq!(uids(&rows_without_inspectors(unread.clone(), 0, 0)), uids(&unread));

        // Two windows, an inspector in each. out_window(10) > stage(11) >
        // deck(12); out_window > tweaker(13) > sidebar(14) > tab(15);
        // main_window(20) > body(21) > tweaker(22, an app View that only
        // shares the name); main_window > tweaker(23) > sidebar(24) >
        // filter(25); main_window > footer(26), after the inspector.
        let windows = vec![
            row(10, 0, true),
            row(11, 1, true),
            row(12, 2, false),
            inspector(13, 1),
            row(14, 2, true),
            row(15, 3, false),
            row(20, 0, true),
            row(21, 1, true),
            crate::widget_tree::FlatTreeRow { name: "tweaker".to_string(), ..row(22, 2, false) },
            inspector(23, 1),
            row(24, 2, true),
            row(25, 3, false),
            row(26, 1, false),
        ];
        let kept = vec![10, 11, 12, 20, 21, 22, 26];
        let kept_children = vec![true, true, false, true, true, false, false];
        // Opened on the main window: its own inspector is borrowed, so its
        // row reads uid 0 and no type, and the one in the other window is
        // known only by its type.
        let mut from_main = windows.clone();
        from_main[9].uid = 0;
        from_main[9].inspector = false;
        let out = rows_without_inspectors(from_main, 23, 24);
        assert_eq!(uids(&out), kept);
        assert_eq!(has_children(&out), kept_children);
        // Opened on the output window: the same rows go, the other way round.
        let mut from_output = windows.clone();
        from_output[3].uid = 0;
        from_output[3].inspector = false;
        let out = rows_without_inspectors(from_output, 13, 14);
        assert_eq!(uids(&out), kept);
        assert_eq!(has_children(&out), kept_children);
        // Read between events, nothing borrowed and no host named: the type
        // alone takes both out.
        let out = rows_without_inspectors(windows.clone(), 0, 0);
        assert_eq!(uids(&out), kept);
        assert_eq!(has_children(&out), kept_children);
        // An inspector that is its window's only child leaves a leaf window,
        // and the next window's rows are untouched.
        let out = rows_without_inspectors(
            vec![
                row(30, 0, true),
                inspector(31, 1),
                row(32, 2, false),
                row(40, 0, true),
                row(41, 1, false),
            ],
            0,
            0,
        );
        assert_eq!(uids(&out), vec![30, 40, 41]);
        assert_eq!(has_children(&out), vec![false, true, false]);
    }

    fn layout_ask(reference: &str, from: &str, to: &str) -> TweakConvert {
        TweakConvert {
            reference: reference.to_string(),
            from: from.to_string(),
            to: to.to_string(),
            size: None,
        }
    }

    #[test]
    fn a_dock_ask_is_offered_for_a_named_plain_container_with_something_in_it() {
        let frame = DockFacts {
            ty: "View",
            parent_ty: "View",
            has_children: true,
            named: true,
            in_list: false,
            in_body: true,
            in_panel: false,
        };
        assert_eq!(dock_gate_of(&frame), DockGate::Can);
        assert_eq!(dock_gate_of(&DockFacts { ty: "Grid", ..frame }), DockGate::Can);
        // Types whose sizing the wrap cannot speak for, the Dock included.
        for ty in ["Button", "Dock", "Window", "KeyboardView", "Label", "", "-"] {
            assert_eq!(dock_gate_of(&DockFacts { ty, ..frame }), DockGate::No, "{ty}");
        }
        // Only parents that lay children out by flow: the window's body and
        // the plain containers. Parents that find a child by its name, one
        // whose children come from Rust, and one that cannot be read, not.
        for parent_ty in ["Grid", "KeyboardView"] {
            assert_eq!(dock_gate_of(&DockFacts { parent_ty, ..frame }), DockGate::Can, "{parent_ty}");
        }
        for parent_ty in ["Window", "PageFlip", "Popover", "Splitter", "StoryCanvas", ""] {
            assert_eq!(dock_gate_of(&DockFacts { parent_ty, ..frame }), DockGate::No, "{parent_ty}");
        }
        // The window's own chrome, a list item, an empty or anonymous one.
        assert_eq!(dock_gate_of(&DockFacts { in_body: false, ..frame }), DockGate::No);
        assert_eq!(dock_gate_of(&DockFacts { in_list: true, ..frame }), DockGate::No);
        assert_eq!(dock_gate_of(&DockFacts { has_children: false, ..frame }), DockGate::No);
        assert_eq!(dock_gate_of(&DockFacts { named: false, ..frame }), DockGate::No);
        assert_eq!(dock_gate_of(&DockFacts { in_panel: true, ..frame }), DockGate::No);
        // Already a tab's body: said, not offered -- whatever else is true.
        let body = DockFacts { parent_ty: "Dock", named: false, has_children: false, ..frame };
        assert_eq!(dock_gate_of(&body), DockGate::InDock);
        assert_eq!(dock_gate_of(&DockFacts { ty: "Tab", ..body }), DockGate::No);
        assert_eq!(dock_gate_of(&DockFacts { in_panel: true, ..body }), DockGate::No);
        assert_eq!(dock_gate_of(&DockFacts { in_body: false, ..body }), DockGate::No);
    }

    #[test]
    fn a_carried_out_dock_ask_is_found_again_from_the_tab_body() {
        let converts = vec![
            layout_ask("/w/frame", "View", "grid"),
            layout_ask("/w/frame", "View", "dock"),
            layout_ask("/w/View.2", "View", "dock"),
            layout_ask("/w/side/panel", "View", "dock"),
        ];
        let renames = vec![TweakRename {
            reference: "/w/View.2".to_string(),
            from: String::new(),
            to: "stage".to_string(),
        }];
        let found = |body: &str| dock_ask_done_by(&converts, &renames, body);
        // The wrap as asked, under another dock name the edit had to pick,
        // and a tab with a sibling index.
        for body in ["/w/frame_dock/frame", "/w/frames/frame", "/w/frame_dock/frame.2"] {
            assert_eq!(found(body), Some(&converts[1]), "{body}");
        }
        // A rename done in the same edit names the tab.
        assert_eq!(found("/w/stage_dock/stage"), Some(&converts[2]));
        assert_eq!(found("/w/side/panel_dock/panel"), Some(&converts[3]));
        // Another parent, another tab name, or no dock level: no ask's body.
        for body in [
            "/w/side/frame_dock/frame",
            "/w/frame_dock/other",
            "/w/panel_dock/panel",
            "/w/frame",
            "/frame",
            "frame",
        ] {
            assert_eq!(found(body), None, "{body}");
        }
    }

    #[test]
    fn a_dock_ask_toggles_on_and_off_and_leaves_a_grid_ask_standing() {
        let mut converts = Vec::new();
        // Ticked, then ticked again (a repeated change): one ask, the newer.
        assert!(!converts_set(&mut converts, layout_ask("/w/frame", "View", "dock"), true));
        let mut sized = layout_ask("/w/frame", "View", "dock");
        sized.size = Some((820.0, 412.0));
        assert!(converts_set(&mut converts, sized.clone(), true));
        assert_eq!(converts, vec![sized.clone()]);
        // A grid ask on the same widget stands beside it.
        assert!(!converts_set(&mut converts, layout_ask("/w/frame", "View", "grid"), true));
        assert_eq!(convert_for(&converts, "/w/frame", false).map(|c| c.to.as_str()), Some("grid"));
        assert_eq!(convert_for(&converts, "/w/frame", true), Some(&sized));
        // `make flex` replaces the grid ask in its own family only.
        assert!(converts_set(&mut converts, layout_ask("/w/frame", "View", "flex"), true));
        assert_eq!(converts.len(), 2);
        assert_eq!(convert_for(&converts, "/w/frame", false).map(|c| c.to.as_str()), Some("flex"));
        // Taking the layout ask back leaves the dock ask, and the other way.
        assert!(converts_set(&mut converts, layout_ask("/w/frame", "View", "flex"), false));
        assert_eq!(converts, vec![sized.clone()]);
        assert!(!converts_set(&mut converts, layout_ask("/w/side", "View", "dock"), false));
        assert!(!converts_set(&mut converts, layout_ask("/w/frame", "View", "grid"), true));
        assert!(converts_set(&mut converts, layout_ask("/w/frame", "View", "dock"), false));
        assert_eq!(converts, vec![layout_ask("/w/frame", "View", "grid")]);
        assert!(convert_for(&converts, "/w/frame", true).is_none());
    }

    #[test]
    fn stored_asks_fold_in_behind_the_sessions_own_one_per_family() {
        let mut session = vec![layout_ask("/w/frame", "View", "flex")];
        converts_merge(
            &mut session,
            vec![
                layout_ask("/w/frame", "View", "grid"),
                layout_ask("/w/frame", "View", "dock"),
                layout_ask("/w/frame", "Grid", "dock"),
                layout_ask("/w/side", "View", "grid"),
            ],
        );
        assert_eq!(
            session,
            vec![
                layout_ask("/w/frame", "View", "flex"),
                layout_ask("/w/frame", "View", "dock"),
                layout_ask("/w/side", "View", "grid"),
            ]
        );
    }

    #[test]
    fn the_layout_store_reads_old_and_new_lines_and_an_old_reader_keeps_its_asks() {
        // A file from before dock asks: three columns, CRLF or not.
        let old = layout_store_parse(
            "# makepad layout conversions\n# reference\tcurrent type\twanted layout\n\
             /w/frame\tView\tgrid\r\n\n/w/side\tGrid\tflex\n/w/short\tView\n",
        );
        assert_eq!(
            old,
            vec![layout_ask("/w/frame", "View", "grid"), layout_ask("/w/side", "Grid", "flex")]
        );
        // The new shape round-trips, layout lines first whatever the order
        // the asks were made in, the size only on a dock line that has one.
        let mut dock = layout_ask("/w/frame", "View", "dock");
        dock.size = Some((820.0, 412.5));
        let mut flex = layout_ask("/w/side", "Grid", "flex");
        flex.size = Some((10.0, 10.0));
        let asks = vec![
            dock.clone(),
            layout_ask("/w/frame", "View", "grid"),
            layout_ask("/w/list", "View", "dock"),
            flex.clone(),
        ];
        let text = layout_store_text(&asks);
        let lines: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(
            lines,
            vec![
                "/w/frame\tView\tgrid",
                "/w/side\tGrid\tflex",
                "/w/frame\tView\tdock\t820x412.5",
                "/w/list\tView\tdock",
            ]
        );
        assert_eq!(
            layout_store_parse(&text),
            vec![
                layout_ask("/w/frame", "View", "grid"),
                layout_ask("/w/side", "Grid", "flex"),
                dock.clone(),
                layout_ask("/w/list", "View", "dock"),
            ]
        );
        // The reader from before dock asks, as it was: columns 0-2 of every
        // line with at least three, the first ask per widget kept.
        let mut old_reader: Vec<(&str, &str, &str)> = Vec::new();
        for line in text.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() < 3 {
                continue;
            }
            if !old_reader.iter().any(|(reference, _, _)| *reference == cols[0]) {
                old_reader.push((cols[0], cols[1], cols[2]));
            }
        }
        assert_eq!(
            old_reader,
            vec![("/w/frame", "View", "grid"), ("/w/side", "Grid", "flex"), ("/w/list", "View", "dock")]
        );
        // A size that does not read is no size, not no ask.
        for cell in ["wide", "820x", "0x400", "820x400x2", ""] {
            let read = layout_store_parse(&format!("/w/frame\tView\tdock\t{cell}\n"));
            assert_eq!(read, vec![layout_ask("/w/frame", "View", "dock")], "{cell}");
        }
    }

    #[test]
    fn a_dock_wrap_takes_its_ids_from_the_container_name() {
        let ids = |a: &str, b: &str, c: &str, d: &str| {
            (a.to_string(), b.to_string(), c.to_string(), d.to_string())
        };
        assert_eq!(dock_ids("frame"), ids("frame_dock", "frame", "FrameBody", "Frame"));
        assert_eq!(
            dock_ids("side_panel"),
            ids("side_panel_dock", "side_panel", "SidePanelBody", "Side panel")
        );
        assert_eq!(dock_ids("stage2"), ids("stage2_dock", "stage2", "Stage2Body", "Stage2"));
        assert_eq!(dock_name("/window/body/frame", None), "frame");
        assert_eq!(dock_name("/window/body/frame.2", None), "frame");
        assert_eq!(dock_name("frame", None), "frame");
        assert_eq!(dock_name("/window/body/frame", Some("stage")), "stage");
        assert_eq!(dock_name("/window/body/frame", Some("")), "frame");
        assert_eq!(dsl_points(412.0), "412.");
        assert_eq!(dsl_points(412.46), "412.5");
    }

    #[test]
    fn the_dock_instructions_carry_the_ids_the_measured_size_and_a_standing_grid_ask() {
        let text = dock_transform_text("/window/body/frame", "View", Some((820.0, 412.0)), None, None);
        for want in [
            "frame_dock := Dock{",
            "root := DockTabs{tabs: [@frame] selected: 0 closable: false}",
            "frame := DockTab{name: \"Frame\" template: @PermanentTab kind: @FrameBody}",
            "FrameBody := <its type as written>{width: Fill height: Fill",
            "width: 820. and height: 412. + max(theme.tab_height, 25.)",
            "`<value> + max(theme.tab_height, 25.)`",
            "where the parent fits that axis",
            "dock_border_size",
            "`View` is only the Rust type",
            "targets `frame_dock`",
            "/window/body/frame_dock/frame",
            "do not wrap it again",
        ] {
            assert!(text.contains(want), "missing `{want}` in: {text}");
        }
        assert!(!text.contains("  "), "a line break leaked spaces: {text}");
        assert!(!text.contains("Grid") && !text.contains("rename"), "{text}");
        let grid = dock_transform_text("/window/body/frame", "View", None, None, Some("grid"));
        assert!(grid.contains("`FrameBody` is a Grid"), "{grid}");
        assert!(
            grid.contains("read that size off the running app and add max(theme.tab_height, 25.)"),
            "{grid}"
        );
        let renamed =
            dock_transform_text("/window/body/-", "Grid", None, Some("stage"), Some("flex"));
        for want in ["stage_dock := Dock{", "@StageBody", "rename to `stage`", "`StageBody` is a View"] {
            assert!(renamed.contains(want), "missing `{want}` in: {renamed}");
        }
    }

    #[test]
    fn state_reports_a_grid_ask_as_before_and_a_dock_ask_with_its_instructions() {
        let mut dock = layout_ask("/w/frame", "View", "dock");
        dock.size = Some((820.0, 412.5));
        let converts = vec![layout_ask("/w/frame", "View", "grid"), dock];
        let renames = vec![TweakRename {
            reference: "/w/frame".to_string(),
            from: "frame".to_string(),
            to: "stage".to_string(),
        }];
        let json = converts_json(&converts, &renames);
        assert!(json.starts_with("[{\"ref\":\"/w/frame\",\"from\":\"View\",\"to\":\"grid\"},{"), "{json}");
        assert!(json.contains(",\"to\":\"dock\",\"name\":\"stage\",\"size\":[820,412.5],\"do\":\""), "{json}");
        assert!(json.contains("`StageBody` is a Grid"), "{json}");
        assert!(json.ends_with("\"}]"), "{json}");
        assert_eq!(json.matches("\"do\"").count(), 1);
    }

    /// A panel and nothing built on it: no sidebar, no theme resolved. The
    /// mix section keeps its whole state on the struct -- it has to, because
    /// the sidebar is dropped and rebuilt whenever the panel's own palette
    /// moves -- so this is enough to ask the section what it did.
    /// An edit through the bridge takes nothing from the pointer: the overlay stays as it was.
    #[test]
    fn a_remote_apply_leaves_the_overlay_off() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        crate::widget_tree::set_ui_root(&mut cx, &widget);
        let uid = widget.widget_uid().0.to_string();
        let args = [("path", "panel"), ("uid", uid.as_str()), ("prop", "height"), ("value", "100")].map(|(k, v)| (k.to_string(), v.to_string()));
        let applied = tweak_callback(&mut cx, "apply", &args).expect("the edit applies");
        assert!(applied.contains("\"ok\":1"), "{applied}");
        assert!(!tweak_is_on(), "the edit switched the overlay on");
    }

    fn bare_panel(cx: &mut Cx) -> WidgetRef {
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let widgets = vm.module(id!(widgets));
            let value = vm.value(widgets, LiveId::from_str("Tweaker"));
            WidgetRef::script_from_value(vm, value)
        })
    }

    /// Open the mix section for real, on the sheet named, with every theme
    /// the library ships resolved.
    ///
    /// The whole cost of the lab is here -- a sheet on, a module rebuilt and
    /// the tokens read, once per theme -- which is why the tests that only
    /// ask what the rows did do not pay it. The ones that ask what is ON THE
    /// APP have to: on a lab that was never entered every method under test
    /// is a no-op over no rows, and a test of no-ops asserts nothing whatever
    /// it calls. `is_open` is the assertion that says which kind this is.
    fn open_the_mix_on(cx: &mut Cx, panel: &mut Tweaker, sheet: crate::desktop_style::DesktopStyle) {
        use crate::desktop_style::{install, StyleSheet};
        cx.with_vm(|vm| install(vm, StyleSheet::load(sheet.sheet(false))));
        crate::set_base_theme(cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.toggle_equalizer(cx);
        assert!(panel.eq_lab.is_open(), "the lab was never entered, so nothing below tests anything");
        // The frame that opening asks for: a reading, and nothing installed.
        panel.eq_settle(cx, 0.0);
        assert_eq!(panel.eq_lab.rebuilds(), 0, "opening the section rebuilt the module");
    }

    /// The Theme tab's head, laid out for real.
    ///
    /// A press lands on a rectangle, and a control that was never drawn has
    /// no rectangle -- so a test that presses anything in this head comes
    /// through here first. The uid a press is ROUTED by is taken at the draw
    /// as well, which is the other half of the same reason.
    fn draw_the_theme_head(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef) {
        draw_the_theme_head_at(cx, panel, head, 320.0);
    }

    /// The same, in a column `width` points wide: what the sidebar hands
    /// the head at that width once its own padding is taken off.
    fn draw_the_theme_head_at(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, width: f64) {
        use crate::makepad_draw::cx_draw::CxDraw;
        let size = Vec2d { x: width, y: 700.0 };
        let pass = DrawPass::new(cx);
        pass.set_size(cx, size);
        let mut draw_list = DrawList2d::new(cx);
        // A window's overlay, which is what a colour control's popover draws
        // into: a head drawn with one of the builder's popovers up has to
        // have somewhere to put it.
        let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, None);
        draw_list.begin_always(&mut cx2d);
        overlay.begin(&mut cx2d);
        cx2d.begin_root_turtle(size, Layout::flow_down());
        panel.draw_equalizer(&mut cx2d, head);
        // Both sections, in the order the tab draws them: the builder's fold
        // sits in the picker row beside the mix's, and a test that pressed
        // one would otherwise be pressing a control nothing had drawn.
        panel.draw_theme_builder(&mut cx2d, head);
        head.draw_all(&mut cx2d, &mut Scope::empty());
        cx2d.end_pass_sized_turtle();
        overlay.end(&mut cx2d);
        draw_list.end(&mut cx2d);
        cx2d.end_pass(&pass);
    }

    /// One press, taken the whole way a hand takes it: down on the control,
    /// up again on it, and the actions that came out routed through the
    /// panel's own `handle_sidebar_actions`.
    ///
    /// The routing is the point. A button that draws, hovers and clicks is
    /// still a button attached to nothing if its uid never reached the
    /// panel, and nothing on the screen tells the difference -- so no test
    /// of a control in this panel calls the method behind it directly.
    fn one_press_on(cx: &mut Cx, panel: &mut Tweaker, root: &WidgetRef, target: &WidgetRef) {
        let face = target.area().rect(cx);
        assert!(face.size.x > 0.0, "the control was never drawn, so the press lands nowhere");
        one_press_at(cx, panel, root, face.pos + face.size * 0.5);
    }

    /// The same press, at a point rather than on a control: what a chip of
    /// the carousel needs, since the carousel is one control and the chip is
    /// a part of it.
    fn one_press_at(cx: &mut Cx, panel: &mut Tweaker, root: &WidgetRef, at: Vec2d) {
        let actions = a_press_at(cx, panel, root, at);
        assert!(!actions.is_empty(), "the press produced no action whatever");
    }

    /// The press itself, and what came of it, without that assertion: what a
    /// test of a control it expects to be DEAF needs, since a dimmed button
    /// answers nothing at all and the nothing is the assertion.
    fn a_press_on(cx: &mut Cx, panel: &mut Tweaker, root: &WidgetRef, target: &WidgetRef) -> Vec<Action> {
        let face = target.area().rect(cx);
        assert!(face.size.x > 0.0, "the control was never drawn, so the press lands nowhere");
        a_press_at(cx, panel, root, face.pos + face.size * 0.5)
    }

    fn a_press_at(cx: &mut Cx, panel: &mut Tweaker, root: &WidgetRef, at: Vec2d) -> Vec<Action> {
        use std::cell::Cell;
        const WINDOW: WindowId = WindowId(1, 1);
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        let down = Event::MouseDown(MouseDownEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 1.0,
        });
        root.handle_event(cx, &down, &mut Scope::empty());
        cx.handle_actions();
        let up = Event::MouseUp(MouseUpEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 1.1,
        });
        let actions = cx.capture_actions(|cx| {
            root.handle_event(cx, &up, &mut Scope::empty());
        });
        cx.fingers.first_mouse_button = None;
        panel.handle_sidebar_actions(cx, &actions);
        actions
    }

    /// A press with BOTH halves routed through the panel: a colour control
    /// opens its popover on one half or the other -- the builder's, which
    /// can be carried, on the release, since only the release says the
    /// press did not travel -- so the actions of both go to the panel, where
    /// `one_press_on` hands the down's to the frame instead. And a press
    /// left down keeps the pointer, so the next press would go to the
    /// control still holding it.
    fn a_press_down_on(cx: &mut Cx, panel: &mut Tweaker, root: &WidgetRef, target: &WidgetRef) {
        use std::cell::Cell;
        const WINDOW: WindowId = WindowId(1, 1);
        let face = target.area().rect(cx);
        assert!(face.size.x > 0.0, "the control was never drawn, so the press lands nowhere");
        let at = face.pos + face.size * 0.5;
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        let down = Event::MouseDown(MouseDownEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 1.0,
        });
        let actions = cx.capture_actions(|cx| root.handle_event(cx, &down, &mut Scope::empty()));
        let said = !actions.is_empty();
        panel.handle_sidebar_actions(cx, &actions);
        let up = Event::MouseUp(MouseUpEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 1.1,
        });
        let actions = cx.capture_actions(|cx| root.handle_event(cx, &up, &mut Scope::empty()));
        cx.fingers.first_mouse_button = None;
        assert!(said || !actions.is_empty(), "the press produced no action whatever");
        panel.handle_sidebar_actions(cx, &actions);
        // No event loop here ends the capture on the release; a control
        // still holding the pointer would hear the next press's moves.
        let taken = if let Event::MouseDown(e) = &down { e.handled.get() } else { Area::Empty };
        down.unhandle(cx, &taken);
    }

    /// A folder for this panel's themes that is this test's alone, removed
    /// with the turn that made it.
    ///
    /// Nothing here touches the process environment. The store's own folder
    /// answers to a variable, and a test that writes one races every read of
    /// it on every other thread the runner has -- which on Windows corrupted
    /// the heap partway through a full run, while either test alone was
    /// fine. The panel is told where its themes live instead, which is the
    /// seam the store's own `_in` calls are built on and the same one a host
    /// keeping its themes elsewhere would use.
    ///
    /// The name carries the process and a count, so that two tests running
    /// side by side never share a folder and a run that panicked cannot
    /// leave a theme behind for the next one to find.
    fn a_store_of_its_own(panel: &mut Tweaker) -> StoreTurn {
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let turn = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "makepad-tweaker-themes-{}-{turn}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a folder to keep this test's themes in");
        panel.themes_dir = Some(dir.clone());
        StoreTurn { dir }
    }

    struct StoreTurn {
        dir: std::path::PathBuf,
    }

    impl Drop for StoreTurn {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A blend that is really in force: the dark base theme brought up beside
    /// whatever the section was opened on, and installed through the same
    /// settle the draw goes through.
    fn mix_in_the_dark_base(cx: &mut Cx, panel: &mut Tweaker, now: f64) {
        use crate::theme_lab::{BlendTheme, RELATIVE_TOTAL};
        let row = panel
            .eq_lab
            .index_of(BlendTheme::Base(crate::theme_tokens::Scheme::Dark))
            .expect("the dark base theme is one of the dark group's rows");
        panel.eq_set_mode(WeightMode::Absolute);
        panel.eq_gesture_ended(row, RELATIVE_TOTAL);
        let was = panel.eq_lab.rebuilds();
        panel.eq_settle(cx, now);
        assert_eq!(panel.eq_lab.rebuilds(), was + 1, "the mix never went in");
        the_reload_lands(cx, panel, now);
    }

    /// The tick a `cx.request_style_reload()` lands on, driven by hand.
    ///
    /// An install is a choice written onto the Cx and a reload asked for; it
    /// is that reload that re-runs `script_mod` and rebuilds every template
    /// the app's widgets are made from, and until it has run nothing an
    /// install did is on the screen. `app_main!`'s `Event::LiveEdit` arm is
    /// the module re-run (the app is the library itself here); the panel's own
    /// arm is `eq_module_rebuilt`; the draw after it is `eq_settle`.
    ///
    /// It also holds the loop shut. The panel is told about every rebuild,
    /// including the one its own install asked for, so the apply that follows
    /// MUST find the mix already in force and install nothing -- otherwise
    /// every install asks for the reload that asks for the next install, with
    /// a module rebuild inside the turn.
    fn the_reload_lands(cx: &mut Cx, panel: &mut Tweaker, now: f64) {
        assert!(
            std::mem::take(&mut cx.pending_style_reload),
            "nothing asked for the style reload that carries an install to the app"
        );
        cx.pending_live_edit_request = false;
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.eq_module_rebuilt();
        let was = panel.eq_lab.rebuilds();
        panel.eq_settle(cx, now);
        assert_eq!(
            panel.eq_lab.rebuilds(),
            was,
            "the landing installed again over a mix that is already in force"
        );
        assert!(
            !cx.pending_style_reload,
            "the landing asked for the reload that told it about the landing"
        );
    }

    /// The colour the theme in force carries, off the module the widgets are
    /// built from.
    fn theme_color(cx: &mut Cx, key: &str) -> Option<u32> {
        cx.with_vm(|vm| {
            let theme = vm.module(LiveId::from_str("theme"));
            vm.value(theme, LiveId::from_str(key)).as_color()
        })
    }

    /// One number the theme in force carries, off the same module.
    fn theme_value(cx: &mut Cx, key: &str) -> Option<f64> {
        cx.with_vm(|vm| {
            let theme = vm.module(LiveId::from_str("theme"));
            vm.value(theme, LiveId::from_str(key)).as_f64()
        })
    }

    /// The name of the sheet in force, or none where the app is on a bare
    /// base theme.
    fn sheet_in_force(cx: &mut Cx) -> Option<String> {
        cx.with_vm(crate::desktop_style::current_name)
    }

    /// A press on a control locks the pointer to it, and the panel's raw
    /// hover pass has to stand down for as long as it is held -- otherwise
    /// dragging a weight past the switch rows above and below it pops their
    /// tooltips over the thumb, which is a second thing answering one press.
    ///
    /// Held by a real FabSlider taking a real press on its own track, which
    /// is the gesture the fault was reported on. Nothing in a unit test can
    /// let a digit go again -- the release runs in the platform's own event
    /// loop -- so what is pinned here are the two states that matter: nobody
    /// holding, and the thumb held.
    #[test]
    fn nothing_in_the_panel_hovers_while_a_thumb_is_held() {
        use crate::makepad_draw::cx_draw::CxDraw;
        use std::cell::Cell;
        const SIZE: Vec2d = Vec2d { x: 400.0, y: 60.0 };
        const WINDOW: WindowId = WindowId(1, 1);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let slider = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let widgets = vm.module(id!(widgets));
            let value = vm.value(widgets, LiveId::from_str("FabSlider"));
            WidgetRef::script_from_value(vm, value)
        });
        // One draw, so the track has an area a press can land on.
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, SIZE);
        let mut draw_list = DrawList2d::new(&mut cx);
        {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            slider.draw_all(&mut cx2d, &mut Scope::empty());
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        }
        let rect = slider.area().clipped_rect(&cx);
        assert!(rect.size.x > 0.0, "the slider was never drawn, so nothing below holds anything");

        // Nobody is holding the pointer: the panel's hovers are its own.
        assert!(
            Tweaker::hover_is_the_panels_to_take(&cx),
            "the panel refuses a hover with no pointer held anywhere"
        );

        // A press in the middle of the track, which is where a weight is
        // grabbed, and which takes the pointer.
        let at = rect.pos + rect.size * 0.5;
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        let down = Event::MouseDown(MouseDownEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 1.0,
        });
        slider.handle_event(&mut cx, &down, &mut Scope::empty());
        assert!(
            cx.fingers.any_areas_captured(),
            "the slider did not take the press, so this test proves nothing"
        );
        assert!(
            !Tweaker::hover_is_the_panels_to_take(&cx),
            "the panel would take a hover while the thumb is held"
        );
        cx.fingers.first_mouse_button = None;
    }

    /// The rows ARE the group on show. Flipping the switch replaces every
    /// one of them rather than greying out the ones that no longer apply: a
    /// weight on a theme that cannot be in this mix is a number nobody
    /// chose, and one left on screen is a number somebody will move.
    #[test]
    fn the_mixs_rows_are_the_group_the_appearance_switch_is_showing() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        // Opened for real first: the rows are the LAB'S, and on a lab that
        // was never entered every call below is a no-op over no rows.
        open_the_mix_on(&mut cx, &mut panel, crate::desktop_style::DesktopStyle::Omarchy);
        panel.eq_set_appearance(Appearance::Light);
        let light: Vec<String> =
            panel.eq_lab.rows().iter().map(|row| row.label.clone()).collect();
        panel.eq_set_appearance(Appearance::Dark);
        let dark: Vec<String> =
            panel.eq_lab.rows().iter().map(|row| row.label.clone()).collect();
        assert!(!light.is_empty() && !dark.is_empty(), "a group the library ships nothing in");
        for name in &light {
            assert!(!dark.contains(name), "`{name}` is on both sides of the switch");
        }
        assert!(panel.eq_row_uids.len() >= light.len().max(dark.len()), "a group has more themes than the splash has rows for");
        // ...and the mix goes in again, because the rows it was made of are
        // not the rows that are there now.
        assert!(panel.eq_apply_due, "a new group is not a new mix to install");
        assert!(panel.mix_due(0.0), "a press on the switch waits out the drag's settle");
    }

    /// A slider reports a change per pointer move, each install is a module
    /// rebuild of some 52 ms, and the moves arrive on SEPARATE frames --
    /// the panel redraws between them. So a half-second drag has to cost a
    /// handful of installs rather than one per frame, and the value the hand
    /// stopped on has to be one of them.
    ///
    /// Driven as frames for that reason. Forty moves inside a single frame
    /// collapse on the flag alone, which is what the old test measured and
    /// what the redraw beside the real call site made impossible.
    #[test]
    fn a_drag_across_forty_frames_is_a_handful_of_installs() {
        use crate::desktop_style::DesktopStyle;
        use crate::theme_lab::BlendTheme;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let row = panel
            .eq_lab
            .index_of(BlendTheme::Base(crate::theme_tokens::Scheme::Dark))
            .expect("the dark base theme is one of the dark group's rows");
        panel.eq_set_mode(WeightMode::Absolute);
        panel.eq_settle(&mut cx, 1.0);

        // Half a second of drag: a move reported and a frame drawn every
        // 12.5 ms, which is what a display between 60 and 80 Hz hands a
        // panel. Each move is a different weight, so each one is dirty.
        const SPAN: f64 = 0.5;
        const FRAMES: u32 = 40;
        let before = panel.eq_lab.rebuilds();
        for step in 0..FRAMES {
            let now = 2.0 + f64::from(step) * (SPAN / f64::from(FRAMES));
            panel.eq_weight_moved(row, f64::from(step) + 1.0);
            panel.eq_settle(&mut cx, now);
        }
        let during = panel.eq_lab.rebuilds() - before;
        // One per interval, plus the one the first move of the drag earns
        // outright because the settle had long since come round.
        let most = (SPAN / EQ_SETTLE).ceil() as u32 + 1;
        assert!(
            during <= most,
            "a {} ms drag cost {during} module rebuilds -- about {} ms of blocked main thread",
            SPAN * 1000.0,
            during * 52
        );
        // ...and it is a settle and not a mute: the blend moves under the
        // thumb rather than arriving all at once when it stops.
        assert!(during >= 1, "the drag never reached the app at all");

        // The release goes in whatever the settle says, so what is on the app
        // when the hand lets go is what the hand let go of.
        panel.eq_gesture_ended(row, f64::from(FRAMES) + 1.0);
        panel.eq_settle(&mut cx, 2.0 + SPAN);
        assert!(!panel.eq_apply_due, "a move is still waiting after the gesture ended");
        assert!(!panel.eq_lab.is_dirty(), "the app is a blend behind what the rows read");
        assert_eq!(panel.eq_lab.rows()[row].weight, f64::from(FRAMES) + 1.0);
        // And what went in is where the thumb ended up, not where it passed.
        assert!(
            panel.eq_lab.rebuilds() <= before + during + 1,
            "the release installed more than once"
        );
    }

    /// Clicking a row's name takes that theme out of the mix and touches
    /// nothing else. In absolute mode, where a weight is its own, that is
    /// the whole of it: the other rows are not renormalised behind it.
    #[test]
    fn clicking_a_rows_name_takes_that_theme_out_and_leaves_the_rest() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        // Opened for real first: the rows are the LAB'S, and on a lab that
        // was never entered every call below is a no-op over no rows.
        open_the_mix_on(&mut cx, &mut panel, crate::desktop_style::DesktopStyle::Omarchy);
        panel.eq_set_appearance(Appearance::Light);
        panel.eq_set_mode(WeightMode::Absolute);
        for (index, weight) in [(0usize, 10.0), (1, 20.0), (2, 30.0)] {
            panel.eq_weight_moved(index, weight);
        }
        panel.eq_row_cleared(1);
        let weights: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_eq!(weights[0], 10.0, "the row above lost weight it was not asked for");
        assert_eq!(weights[1], 0.0, "the row that was clicked is still in the mix");
        assert_eq!(weights[2], 30.0, "the row below lost weight it was not asked for");
    }

    /// Leaving the section is not leaving it open behind the tab. A mix is in
    /// force over the whole app, so the fold hands the theme back and the tab
    /// switch goes through the same call -- otherwise the only way out of a
    /// blend is a control on a tab nobody is looking at.
    ///
    /// Both doors are driven for real and the answer is read off the APP: the
    /// sheet the section was opened on is back on, and the colour with it.
    /// The old test read the panel's own source and asserted that one call
    /// appeared within four hundred characters of another, which would have
    /// passed with the call wrapped in `if false` -- and, by only ever being
    /// able to look at the tab, is why the picker went unquestioned.
    #[test]
    fn either_door_out_of_the_mix_puts_the_entry_theme_back() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        assert!(entry.is_some(), "the theme in force carries no ground colour to compare");

        // The fold.
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the mix never reached the app");
        assert_eq!(sheet_in_force(&mut cx), None, "a mix stands on its base, not on a sheet");
        panel.toggle_equalizer(&mut cx);
        the_reload_lands(&mut cx, &mut panel, 1.5);
        assert!(!panel.eq_open, "the section is still open");
        assert!(!panel.eq_apply_due, "a mix is still queued behind a closed section");
        assert!(panel.eq_reading.is_empty(), "the reading outlived the mix it read");
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("omarchy"), "the fold did not put the sheet back");
        assert_eq!(theme_color(&mut cx, "color_bg_app"), entry, "the fold left the blend on the app");

        // The tab. Opening again is free -- the themes are still resolved --
        // and the panel has to be ON the Theme tab for walking off it to mean
        // anything.
        panel.panel_tab = PanelTab::Theme;
        panel.toggle_equalizer(&mut cx);
        assert!(panel.eq_lab.is_open());
        panel.eq_settle(&mut cx, 2.0);
        mix_in_the_dark_base(&mut cx, &mut panel, 3.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the second mix never reached the app");
        panel.set_panel_tab(&mut cx, 0);
        the_reload_lands(&mut cx, &mut panel, 3.5);
        assert!(panel.panel_tab == PanelTab::Props, "the tab did not move");
        assert!(!panel.eq_open, "walking off the tab left the section open");
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("omarchy"),
            "walking off the tab did not put the sheet back"
        );
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "walking off the tab left the blend standing over the whole app"
        );
    }

    /// The sibling the review found missing. The picker sits in the same
    /// header six rows above the fold, and picking from it with a mix
    /// standing is somebody saying which theme they want: it wins.
    ///
    /// What used to happen: the preset went on, the style reload dropped the
    /// blend, and the lab still believed it had the section's ENTRY theme
    /// installed -- so the next `- mix` put that back, silently replacing the
    /// theme chosen three clicks earlier while the picker went on naming it.
    #[test]
    fn a_theme_picked_over_a_mix_is_the_theme_that_stays() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        assert_eq!(sheet_in_force(&mut cx), None, "the mix never came on over the sheet");

        // macOS dark, off the picker, with the blend still standing.
        let wanted = ThemeChoice::Builtin(ThemePreset::Sheet("macos-dark"));
        let index = panel
            .theme_entry_list()
            .iter()
            .position(|entry| *entry == wanted)
            .expect("the picker offers macOS dark");
        // Twice, because a pick over a standing mix asks before it throws one
        // away -- see `a_pick_that_would_throw_a_mix_away_asks_first`. What
        // this test is about is what happens once that is answered, which is
        // that the pick wins.
        panel.apply_theme_choice(&mut cx, index);
        panel.apply_theme_choice(&mut cx, index);
        // What `request_style_reload` lands a tick later, and the word the
        // panel owes the lab when it does.
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.eq_module_rebuilt();
        panel.eq_settle(&mut cx, 2.0);

        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("macos-dark"),
            "the pick is not what the app is wearing: either it never went on, \
             or the mix was reinstalled over the top of it"
        );
        let picked = theme_color(&mut cx, "color_bg_app");
        assert!(panel.eq_open, "a press on the picker folded the section away");
        assert!(panel.eq_lab.is_open(), "the section is open over a lab that is not");

        // ...and this is what `- mix` hands back: the theme the picker names,
        // not the one the section happened to be opened on.
        panel.toggle_equalizer(&mut cx);
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("macos-dark"),
            "leaving the mix put back a theme nobody had asked for in three clicks"
        );
        assert_eq!(theme_color(&mut cx, "color_bg_app"), picked);
        assert_eq!(
            panel.theme_preset, index,
            "the picker is naming one theme while the app wears another"
        );
    }

    /// A theme picked in the APP's own chrome, rather than in the panel,
    /// still wins.
    ///
    /// The panel's picker is six rows above the fold and stands the mix down
    /// itself (`theme_choice_takes_the_mix_off`). An app's picker is not in
    /// the panel at all -- `apps/storybook/src/theme.rs::select` is a drop
    /// down in the Controls tab -- and knows nothing about a lab. All it does
    /// is choose a base theme and ask for the style reload that carries it,
    /// which is the same reload a mix rides back up on. Measured with the
    /// section open and a blend standing, picking there moved nothing at all.
    ///
    /// So choosing a base theme takes a standing mix off, and the panel reads
    /// the mix having gone as having been stood down: no reinstall, and the
    /// section opens again on the theme that was picked. Driven here through
    /// the two calls that picker makes, because they are all the library can
    /// see of it.
    #[test]
    fn a_theme_picked_in_the_apps_own_chrome_is_the_theme_that_stays() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        let blend = theme_color(&mut cx, "color_bg_app");

        // The app's picker, in full: a base theme chosen, and the reload
        // asked for. Nothing here has heard of the panel.
        crate::set_base_theme(&mut cx, crate::BaseTheme::Light);
        cx.request_style_reload();
        // `the_reload_lands` asserts on the way through that the landing
        // spent no rebuild and asked for no further reload -- which is the
        // whole question here: a panel that reinstalled would put the blend
        // straight back over the pick, and ask for the reload to do it with.
        the_reload_lands(&mut cx, &mut panel, 2.0);

        let picked = theme_color(&mut cx, "color_bg_app");
        assert_ne!(picked, blend, "the blend went back over the theme just picked");
        assert_eq!(sheet_in_force(&mut cx), None, "a base theme was picked and a sheet is on");
        assert!(panel.eq_open, "the pick folded the section away");
        assert!(panel.eq_lab.is_open(), "the section is open over a lab that is not");

        // ...and what `- mix` hands back is the theme the picker chose, not
        // the sheet the section happened to be opened on three clicks ago.
        panel.toggle_equalizer(&mut cx);
        assert!(
            !cx.pending_style_reload,
            "leaving a lab that had already been stood down rebuilt the module anyway"
        );
        assert_eq!(theme_color(&mut cx, "color_bg_app"), picked, "leaving took the pick away");
        assert_eq!(sheet_in_force(&mut cx), None, "leaving put back a sheet nobody asked for");
    }

    /// A mix is a choice held on the Cx and emitted by `theme_mod`, so
    /// anything that re-runs `script_mod` puts it back up: a theme reload, a
    /// style reload the panel asked for itself, a live edit off the file
    /// watcher. It used to be a blend evaluated once into a module, which
    /// any of those threw away -- and putting it back cost a second rebuild
    /// that the panel had to be told to ask for.
    ///
    /// The panel is still told at the landing, because that is where a file
    /// watcher's live edit arrives too; what it must not do any more is spend
    /// a rebuild on it.
    #[test]
    fn a_rebuild_under_the_mix_leaves_the_mix_standing() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        let blend = theme_color(&mut cx, "color_bg_app");

        // The reload, landing. `the_reload_lands` asserts on the way through
        // that the landing cost no rebuild and asked for no further reload.
        cx.request_style_reload();
        the_reload_lands(&mut cx, &mut panel, 2.0);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            blend,
            "a rebuild under the mix took it off the app"
        );
        assert!(!panel.eq_lab.is_dirty(), "the lab is owed an install over a mix that never came off");
        assert!(!panel.mix_due(2.5), "a settled panel is still asking to install");

        // ...and the sheet the section was opened on is still owed back: a
        // rebuild is not a reason to forget somebody's theme.
        panel.toggle_equalizer(&mut cx);
        the_reload_lands(&mut cx, &mut panel, 3.0);
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("omarchy"));
        assert_ne!(theme_color(&mut cx, "color_bg_app"), blend, "the fold left the blend on the app");
    }

    /// The whole road, and the step it used to stop one short of.
    ///
    /// A widget does not read `mod.theme` when it draws. Its colour was baked
    /// into the template it was built from, as a literal, when that
    /// template's module block ran -- and an APP's templates are built in the
    /// app's own module tail, off `mod.widgets`. So moving `mod.theme` moves
    /// nothing an app drew, and `request_script_reapply`, which re-applies
    /// the tree from the value captured at startup WITHOUT re-running
    /// `script_mod`, walks every widget on the screen and faithfully writes
    /// the old colours back. The mix was going in correctly the whole time
    /// and the app was repainting itself out of it.
    ///
    /// So this test is an app: the library's module, then a tail of its own
    /// with a template derived from `mod.widgets`, a Label built from it, and
    /// the app value captured the way `app_main!` captures it. Then the
    /// sequence a person takes -- panel on, Theme tab, open the fold, move a
    /// weight -- and the tick the reload lands on, which is `app_main!`'s
    /// `Event::LiveEdit` arm written out. The assertion is on the colour that
    /// Label will DRAW with, and not on a token in a module: a module can
    /// carry a mix the screen never shows, which is the whole of the defect.
    /// A theme value reads back through the panel, as a number.
    fn theme_num(cx: &mut Cx, name: &str) -> Option<f64> {
        theme_values(cx).into_iter().find(|(n, _, _, _)| n == name).and_then(|(_, _, v, _)| match v {
            ThemeVal::Num(f) => Some(f),
            _ => None,
        })
    }

    /// The heap held an edit only until the next module run put the theme
    /// file's own value back -- so a number never showed, and a colour showed
    /// until anything rebuilt. Now the run re-emits the edits, and picking a
    /// theme is what takes them off.
    #[test]
    fn an_edit_outlives_the_rebuild_that_used_to_forget_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| crate::script_mod(vm));
        let own = theme_num(&mut cx, "font_size_base").expect("the theme has a base font size");
        assert_ne!(own, 18.0, "pick a value the theme does not already have");
        theme_apply(&mut cx, "font_size_base", "18", "test", None).expect("a number applies");
        theme_apply(&mut cx, "color_bg_app", "#ff0000ff", "test", None).expect("a colour applies");
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        assert_eq!(theme_num(&mut cx, "font_size_base"), Some(18.0), "the rebuild forgot the number");
        assert_eq!(theme_color(&mut cx, "color_bg_app"), Some(0xFF0000FF), "the rebuild forgot the colour");
        // Back at the original is no edit at all: nothing left to pin.
        theme_apply(&mut cx, "font_size_base", &fmt_f64(own), "test", None).expect("back to the original");
        assert!(
            !crate::theme_edits(&mut cx).iter().any(|(n, _)| n == "font_size_base"),
            "an edit set back to the original went on pinning it"
        );
        // And a theme picked from outside is the theme, edits and all.
        crate::set_base_theme(&mut cx, crate::BaseTheme::Light);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        assert_ne!(theme_color(&mut cx, "color_bg_app"), Some(0xFF0000FF), "the edit outlived the pick");
    }

    /// A global re-derives the theme it belongs to. `type_title_l_size` is
    /// `font_size_base + 2 * font_size_contrast` and `space_2` is
    /// `1.0 * space_factor`; a pin on the base left both standing.
    #[test]
    fn a_global_edit_moves_the_ladder_built_from_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| crate::script_mod(vm));
        let base = theme_num(&mut cx, "font_size_base").expect("a base size");
        let contrast = theme_num(&mut cx, "font_size_contrast").expect("a contrast step");
        let title = theme_num(&mut cx, "type_title_l_size").expect("a title size");
        assert_eq!(title, base + 2.0 * contrast, "the ladder is not what this test believes");
        theme_apply(&mut cx, "font_size_base", &fmt_f64(base * 2.0), "test", None).expect("applies");
        theme_apply(&mut cx, "space_factor", "12", "test", None).expect("applies");
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        assert_eq!(theme_num(&mut cx, "font_size_base"), Some(base * 2.0), "the rebuild forgot the global");
        assert_eq!(
            theme_num(&mut cx, "type_title_l_size"),
            Some(base * 2.0 + 2.0 * contrast),
            "font_size_base doubled and the title size built from it stayed at {title}"
        );
        assert_eq!(theme_num(&mut cx, "space_2"), Some(12.0), "space_2 is 1.0 * space_factor and did not follow it");
        // A pick takes the globals off with everything else.
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        assert_eq!(theme_num(&mut cx, "type_title_l_size"), Some(title), "the global outlived the pick");
    }

    /// The same road the mix test drives, for an edit: the app builds a widget
    /// off its own template, the colour it draws with is edited, the reload
    /// lands the way `app_main!` lands it, and the widget draws the edit.
    #[test]
    fn a_colour_edit_reaches_a_widget_the_app_built_after_the_rebuild() {
        use crate::makepad_platform::{Apply, ScriptApply, ScriptValue};
        fn app_script_mod(vm: &mut ScriptVm) -> ScriptValue {
            crate::script_mod(vm);
            vm.heap_mut().new_module(LiveId::from_str("probe_app"));
            vm.eval(ScriptMod::new(&crate::widgets_dir(), "probe_app", "probe_app.splash", 0, 0, "mod.probe_app.AppLabel = mod.widgets.Label{ text: \"x\" }\ntrue\n", &[]));
            let module = vm.module(LiveId::from_str("probe_app"));
            vm.value(module, LiveId::from_str("AppLabel"))
        }
        fn drawn(label: &WidgetRef) -> u32 {
            let colour = label.borrow::<Label>().expect("a Label").draw_text.color;
            let byte = |v: f32| ((v.clamp(0.0, 1.0) * 255.0).round() as u32) & 0xFF;
            (byte(colour.x) << 24) | (byte(colour.y) << 16) | (byte(colour.z) << 8) | byte(colour.w)
        }
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        let (mut label, mut captured) = cx.with_vm(|vm| {
            let value = app_script_mod(vm);
            let object = value.as_object().expect("the app template is an object");
            (WidgetRef::script_from_value(vm, value), vm.heap_mut().new_object_ref(object))
        });
        let before = drawn(&label);
        assert_ne!(before, 0xFF0000FF, "pick a colour the theme does not already draw");
        // `color_label_outer` is the ink a Label draws with (label.rs); in the
        // dark theme it happens to equal `color_text`, which is not the point.
        theme_apply(&mut cx, "color_label_outer", "#ff0000ff", "test", None).expect("the edit applies");
        // The landing, as `app_main!` does it: the module re-run, the app value
        // captured again, the tree re-applied from it.
        cx.with_vm(|vm| {
            let value = vm.with_reload(app_script_mod);
            if let Some(object) = value.as_object() {
                captured = vm.heap_mut().new_object_ref(object);
            }
            ScriptApply::script_apply(
                &mut label,
                vm,
                &Apply::ScriptReapply,
                &mut Scope::empty(),
                ScriptValue::from(captured.as_object()),
            );
        });
        assert_eq!(drawn(&label), 0xFF0000FF, "the app rebuilt and the widget still draws the theme file's own ink");
    }

    /// Forty steps of a drag over half a second are a handful of module runs,
    /// not forty, and the last step is always worn.
    #[test]
    fn a_run_of_edits_is_one_reload_per_settle() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        let panel_ref = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let widgets = vm.module(id!(widgets));
            let panel = vm.value(widgets, LiveId::from_str("Tweaker"));
            WidgetRef::script_from_value(vm, panel)
        });
        let mut panel = panel_ref.borrow_mut::<Tweaker>().expect("a Tweaker");
        for step in 0..40 {
            panel.theme_set(&mut cx, "font_size_base", &format!("{}", 10 + step), "sidebar").expect("a step applies");
            panel.edit_settle_at(&mut cx, step as f64 * 0.0125);
        }
        let most = (0.5_f64 / EQ_SETTLE).ceil() as u32 + 1;
        assert!(panel.edit_reloads >= 1, "a drag of forty edits asked for no module run at all");
        assert!(panel.edit_reloads <= most, "forty edits cost {} module runs; at most {most}", panel.edit_reloads);
        panel.edit_settle_at(&mut cx, 5.0);
        assert!(!panel.edit_reload_due, "the last step of the drag was never worn");
        assert_eq!(theme_num(&mut cx, "font_size_base"), Some(49.0), "the heap does not hold the last step");
    }

    #[test]
    fn a_weight_moved_reaches_a_widget_the_app_built() {
        use crate::desktop_style::{install, DesktopStyle, StyleSheet};
        use crate::makepad_platform::{Apply, ScriptApply, ScriptValue};
        use crate::theme_lab::{BlendTheme, RELATIVE_TOTAL};

        /// An app's `script_mod`: the library, then its own tail. Returns the
        /// app value, as `AppMain::script_mod` does.
        fn app_script_mod(vm: &mut ScriptVm) -> ScriptValue {
            crate::script_mod(vm);
            vm.heap_mut().new_module(LiveId::from_str("probe_app"));
            vm.eval(ScriptMod::new(&crate::widgets_dir(), "probe_app", "probe_app.splash", 0, 0, "mod.probe_app.AppLabel = mod.widgets.Label{ text: \"x\" }\ntrue\n"
                    , &[]));
            let module = vm.module(LiveId::from_str("probe_app"));
            vm.value(module, LiveId::from_str("AppLabel"))
        }

        /// The colour the Label hands its shader, packed the way a theme
        /// token is, so the two can be compared as what they are.
        fn drawn(label: &WidgetRef) -> u32 {
            let colour = label.borrow::<Label>().expect("a Label").draw_text.color;
            let byte = |v: f32| ((v.clamp(0.0, 1.0) * 255.0).round() as u32) & 0xFF;
            (byte(colour.x) << 24) | (byte(colour.y) << 16) | (byte(colour.z) << 8) | byte(colour.w)
        }

        let mut cx = Cx::new(Box::new(|_, _| {}));
        // A theme to open the section ON, so that raising a second one is a
        // blend of two rather than a switch to one.
        cx.with_vm(|vm| install(vm, StyleSheet::load(DesktopStyle::Omarchy.sheet(false))));
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);

        // Startup: the app's module, the app value captured, and a widget
        // built off the app's own template.
        let (label, panel_ref, mut captured) = cx.with_vm(|vm| {
            let value = app_script_mod(vm);
            let object = value.as_object().expect("the app's template is an object");
            let label = WidgetRef::script_from_value(vm, value);
            let captured = vm.heap_mut().new_object_ref(object);
            let widgets = vm.module(id!(widgets));
            let panel = vm.value(widgets, LiveId::from_str("Tweaker"));
            (label, WidgetRef::script_from_value(vm, panel), captured)
        });
        let entry = drawn(&label);
        assert_ne!(entry, 0, "the Label was built with no text colour at all");

        let mut panel = panel_ref.borrow_mut::<Tweaker>().expect("a Tweaker");
        panel.panel_tab = PanelTab::Theme;
        panel.toggle_equalizer(&mut cx);
        assert!(panel.eq_lab.is_open(), "the fold did not open the lab");
        panel.eq_settle(&mut cx, 0.0);
        assert_eq!(panel.eq_lab.rebuilds(), 0, "opening the fold installed something");
        assert_eq!(drawn(&label), entry, "opening the fold moved the app on its own");

        // The weight, and the draw that spends it.
        let row = panel
            .eq_lab
            .index_of(BlendTheme::Base(crate::theme_tokens::Scheme::Dark))
            .expect("the dark base theme is one of the dark group's rows");
        panel.eq_set_mode(WeightMode::Absolute);
        panel.eq_gesture_ended(row, RELATIVE_TOTAL);
        panel.eq_settle(&mut cx, 1.0);
        assert_eq!(panel.eq_lab.rebuilds(), 1, "the mix never went in");
        assert!(
            cx.pending_style_reload,
            "the install asked for a re-apply of the tree and not for the module run that \
             rebuilds the templates the tree is applied FROM -- which is the defect itself"
        );

        // The tick that reload lands on: `app_main!`'s `Event::LiveEdit` arm,
        // written out. The app's own `script_mod` re-runs, the app value is
        // captured AGAIN -- the step a `ScriptReapply` skips, and the reason
        // it wrote the old colours back -- and the tree is re-applied.
        cx.pending_style_reload = false;
        cx.pending_live_edit_request = false;
        let mut label = label;
        cx.with_vm(|vm| {
            let value = vm.with_reload(app_script_mod);
            if let Some(object) = value.as_object() {
                captured = vm.heap_mut().new_object_ref(object);
            }
            ScriptApply::script_apply(
                &mut label,
                vm,
                &Apply::ScriptReapply,
                &mut Scope::empty(),
                ScriptValue::from(captured.as_object()),
            );
        });
        panel.eq_module_rebuilt();
        panel.eq_settle(&mut cx, 1.0);

        let mixed = drawn(&label);
        assert_ne!(mixed, entry, "the weight moved and the widget still draws the old colour");
        assert_eq!(
            Some(mixed),
            theme_color(&mut cx, "color_text"),
            "the widget moved, but not to the blend the module is carrying"
        );
        assert_eq!(panel.eq_lab.rebuilds(), 1, "the landing installed the mix all over again");

        // And the way back out, through the fold, on the same road.
        panel.toggle_equalizer(&mut cx);
        assert!(cx.pending_style_reload, "handing the theme back asked for no module run");
        cx.pending_style_reload = false;
        cx.pending_live_edit_request = false;
        cx.with_vm(|vm| {
            let value = vm.with_reload(app_script_mod);
            if let Some(object) = value.as_object() {
                captured = vm.heap_mut().new_object_ref(object);
            }
            ScriptApply::script_apply(
                &mut label,
                vm,
                &Apply::ScriptReapply,
                &mut Scope::empty(),
                ScriptValue::from(captured.as_object()),
            );
        });
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("omarchy"), "the sheet never came back");
        assert_eq!(drawn(&label), entry, "the fold left the blend on the widget");
    }

    /// The surprise is reproducible. It is drawn from a counter the panel
    /// already keeps and walked on by a constant, not taken off a clock, so
    /// the mix somebody liked can be got back to and this test can pin one.
    #[test]
    fn the_same_seed_is_the_same_surprise() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        // Opened for real first: the rows are the LAB'S, and on a lab that
        // was never entered every call below is a no-op over no rows.
        open_the_mix_on(&mut cx, &mut panel, crate::desktop_style::DesktopStyle::Omarchy);
        panel.eq_set_appearance(Appearance::Light);
        panel.eq_seed = 7;
        panel.eq_surprise();
        let first: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        let moved = panel.eq_seed;
        assert_ne!(moved, 7, "the seed stood still, so every press is the one mix");
        panel.eq_seed = 7;
        panel.eq_surprise();
        let again: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_eq!(first, again, "the same seed drew a different mix");
        assert_eq!(panel.eq_seed, moved, "the same seed walked on to somewhere else");
        // ...and two presses running are two mixes.
        panel.eq_surprise();
        let third: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_ne!(first, third, "every press is the same surprise");
    }

    /// The mix toggle where it now lives -- beside the picker, in
    /// `theme_pick_row` -- and a real press on it opening the lab.
    ///
    /// `is_open` on the LAB, and not the panel's `eq_open` flag, because the
    /// flag is the half that cannot fail. A press that sets the flag and
    /// never reaches `ThemeLab::enter` leaves a section that draws its rows
    /// and moves its sliders over a lab that was never entered, where every
    /// method is a no-op over no rows and the app never wears anything. That
    /// failure shows nothing on the screen, so it is asserted here.
    #[test]
    fn a_press_on_the_mix_toggle_beside_the_picker_opens_the_lab() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        assert!(!head.is_empty(), "the Theme tab has no head");
        // At its address and at no other: the sidebar wiring, the tooltip
        // table and this all name the same path, and a toggle still hanging
        // off the head would mean one of them had not moved.
        let fold = head.child(live_id!(theme_pick_row)).child(live_id!(eq_fold));
        assert!(!fold.is_empty(), "the mix toggle is not beside the picker");
        assert!(
            head.child(live_id!(eq_fold)).is_empty(),
            "the toggle is still a child of the head as well"
        );
        // The head is hidden until the Theme tab is the one on show, and
        // nothing here drives the tabs.
        head.set_visible(&mut cx, true);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(!panel.eq_lab.is_open(), "the lab was open before anything was pressed");

        one_press_on(&mut cx, &mut panel, &head, &fold);
        assert!(panel.eq_open, "the press never reached the toggle");
        assert!(
            panel.eq_lab.is_open(),
            "the section is open over a lab that is not: the press reached the flag and \
             not `ThemeLab::enter`, so every control under it is a no-op"
        );
    }

    /// The surprise from its new home on the appearance row, still reaching
    /// `randomize` -- and still not a rung of the row it sits on.
    ///
    /// It shares a row with four switches now, so what is asserted is the
    /// distinction: the press does its one thing, and the mode the row is
    /// showing is exactly the mode it was showing before. A command that
    /// took the row's selection would be a third choice nobody made.
    #[test]
    fn a_press_on_the_surprise_beside_the_modes_still_reaches_the_lab() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, crate::desktop_style::DesktopStyle::Omarchy);
        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        head.set_visible(&mut cx, true);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let row = head.child(live_id!(eq_body)).child(live_id!(eq_appearance_row));
        let surprise = row.child(live_id!(eq_random));
        assert!(!surprise.is_empty(), "the surprise is not on the appearance row");

        let seed = panel.eq_seed;
        let mode = panel.eq_lab.mode();
        let before: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        one_press_on(&mut cx, &mut panel, &head, &surprise);
        assert_ne!(panel.eq_seed, seed, "the press never reached the surprise");
        let after: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_ne!(before, after, "the seed walked on and no weight in the lab moved");
        assert_eq!(
            panel.eq_lab.mode(),
            mode,
            "the command took the switch row with it, so it is a third rung after all"
        );
    }

    /// Saving a mix is somebody saying that this mix is a theme now, and the
    /// panel has to mean it all the way down.
    ///
    /// What used to happen: the file was written and the picker named it,
    /// while the LAB still held the theme the section had been opened on --
    /// so the next `- mix` quietly put that back, with the picker still
    /// naming the theme that had just been saved. The file on disk was right
    /// and re-picking its row recovered, which is what made it easy to miss.
    ///
    /// Driven through the real store, in a directory of this test's own.
    #[test]
    fn saving_a_mix_makes_it_the_theme_the_mix_hands_back() {
        use crate::desktop_style::DesktopStyle;
        use crate::theme_lab::{BlendTheme, RELATIVE_TOTAL};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        let blend = theme_color(&mut cx, "color_bg_app");
        assert!(blend.is_some() && blend != entry, "the mix never reached the app");

        panel.theme_name = "mixed_down".to_string();
        panel.save_theme_as(&mut cx);
        assert_eq!(
            panel.theme_saved(),
            Some("mixed_down"),
            "the save did not take: {}",
            panel.theme_msg
        );
        // The picker names what was written...
        let entries = panel.theme_entry_list();
        assert!(
            matches!(
                entries.get(panel.theme_choice_index(&entries)),
                Some(ThemeChoice::Saved(name)) if name == "mixed_down"
            ),
            "the picker is not naming the theme just saved"
        );
        // ...and the section is still open, on it.
        assert!(panel.eq_open && panel.eq_lab.is_open(), "saving folded the section away");

        // A second mix, so that leaving has something to put back, and then
        // out through the one door: what comes back is what the picker names,
        // pinned tokens and all, and not the sheet the section was opened on.
        let row = panel
            .eq_lab
            .index_of(BlendTheme::Sheet("omarchy"))
            .expect("the theme the section was opened on is one of the rows");
        panel.eq_set_mode(WeightMode::Absolute);
        // A quarter and not a half: the mix that was saved was half of each,
        // so the same weights again would be the same blend and this would
        // prove nothing.
        panel.eq_gesture_ended(row, RELATIVE_TOTAL / 4.0);
        panel.eq_settle(&mut cx, 2.0);
        // The install's own reload, landing, the way `mix_in_the_dark_base`
        // lands the first one: until it has run, the module still carries the
        // mix that was saved.
        the_reload_lands(&mut cx, &mut panel, 2.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), blend, "the second mix never went in");
        panel.toggle_equalizer(&mut cx);
        // The reload that carries the theme back, landing: putting a theme
        // back is a choice written onto the Cx and a reload asked for, the
        // same as putting a mix on.
        the_reload_lands(&mut cx, &mut panel, 3.0);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            blend,
            "`- mix` put back the theme the section was opened on, while the \
             picker went on naming the one that was saved"
        );
        assert_eq!(
            sheet_in_force(&mut cx),
            None,
            "a theme saved off a mix stands on a base, and a sheet came back with it"
        );
    }

    // -----------------------------------------------------------------
    // the builder
    // -----------------------------------------------------------------

    /// Open the builder section for real, on the sheet named.
    ///
    /// The mix's helper without the second of waiting: entering the builder
    /// resolves no themes at all -- it reads three choices off the `Cx` --
    /// so this costs what the module rebuild above it costs and nothing
    /// more. `is_open` is the assertion that says the section is a section:
    /// on a builder that was never entered every method under test is a
    /// no-op, and a test of no-ops asserts nothing whatever it calls.
    fn open_the_build_on(cx: &mut Cx, panel: &mut Tweaker, sheet: crate::desktop_style::DesktopStyle) {
        use crate::desktop_style::{install, StyleSheet};
        cx.with_vm(|vm| install(vm, StyleSheet::load(sheet.sheet(false))));
        crate::set_base_theme(cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.toggle_theme_builder(cx);
        assert!(
            panel.tb_builder.is_open(),
            "the builder was never entered, so nothing below tests anything"
        );
        panel.tb_settle(cx, 0.0);
        assert_eq!(panel.tb_builder.rebuilds(), 0, "opening the section rebuilt the module");
    }

    /// The tick a built theme's `request_style_reload` lands on, driven by
    /// hand; `the_reload_lands` for the other section, and it holds the same
    /// loop shut. The panel is told about every rebuild including the one
    /// its own install asked for, so the apply that follows MUST find its
    /// theme already in force and install nothing.
    fn the_build_reload_lands(cx: &mut Cx, panel: &mut Tweaker, now: f64) {
        assert!(
            std::mem::take(&mut cx.pending_style_reload),
            "nothing asked for the style reload that carries an install to the app"
        );
        cx.pending_live_edit_request = false;
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.tb_module_rebuilt();
        let was = panel.tb_builder.rebuilds();
        panel.tb_settle(cx, now);
        assert_eq!(
            panel.tb_builder.rebuilds(),
            was,
            "the landing installed again over a theme that is already in force"
        );
        assert!(
            !cx.pending_style_reload,
            "the landing asked for the reload that told it about the landing"
        );
    }

    /// The landing as the PANEL does it, with both sections told and both
    /// settled -- which is what a test of the two taking turns needs, since
    /// one reload carries whatever either of them just did.
    fn the_reload_lands_for_both(cx: &mut Cx, panel: &mut Tweaker, now: f64) {
        assert!(
            std::mem::take(&mut cx.pending_style_reload),
            "nothing asked for the style reload that carries an install to the app"
        );
        cx.pending_live_edit_request = false;
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.eq_module_rebuilt();
        panel.tb_module_rebuilt();
        panel.eq_settle(cx, now);
        panel.tb_settle(cx, now);
        assert!(
            !cx.pending_style_reload,
            "the landing asked for the reload that told it about the landing"
        );
    }

    /// A built theme that is really in force: a strong favourite, a triadic
    /// harmony and the saturation at the far end, installed through the same
    /// settle the draw goes through, and its reload landed.
    fn a_built_theme_in_force(cx: &mut Cx, panel: &mut Tweaker, now: f64) {
        a_palette_grown_from(panel, 0xE0_5A_18_FF, Harmony::Triadic);
        panel.tb_gesture_ended(BuildRow::Saturation, 100.0);
        let was = panel.tb_builder.rebuilds();
        panel.tb_settle(cx, now);
        assert_eq!(panel.tb_builder.rebuilds(), was + 1, "the built theme never went in");
        the_build_reload_lands(cx, panel, now);
    }

    /// The plain palette of a harmony, grown from a favourite, on the
    /// controls and owed its install -- what pressing that harmony's chip on
    /// a strip grown from that colour comes to, without a strip to press.
    fn a_palette_grown_from(panel: &mut Tweaker, favourite: u32, harmony: Harmony) {
        let params = panel.tb_builder.params();
        panel.tb_builder.set(BuilderParams { favourite, ..params }.with_harmony(harmony));
        panel.tb_suggest_due = true;
        panel.tb_built_changed();
    }

    /// The lightness carried over its middle to the other appearance's house
    /// page, by the row a hand would use: what the dark and light buttons
    /// were before the lightness became the only control of it.
    fn across_the_middle(panel: &mut Tweaker) {
        let dark = panel.tb_builder.params().dark();
        let there = BuilderParams::house(!dark).lightness * 100.0;
        panel.tb_gesture_ended(BuildRow::Lightness, there);
        assert_eq!(panel.tb_builder.params().dark(), !dark, "the lightness did not cross its middle");
    }

    /// Every colour and number the theme in force carries, by name. What a
    /// saved theme can hold, and therefore what a save has to bring back.
    fn theme_tokens_now(cx: &mut Cx) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = theme_values(cx)
            .into_iter()
            .map(|(name, _, value, _)| (name, theme_val_text(value)))
            .collect();
        out.sort();
        out
    }

    /// Opening the section installs nothing. The controls open on the house
    /// settings and an untouched builder has built nothing, so the screen
    /// keeps whatever it was wearing -- sheet and all.
    #[test]
    fn opening_the_builder_installs_nothing() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let entry_sheet = {
            open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
            sheet_in_force(&mut cx)
        };
        let entry = theme_color(&mut cx, "color_bg_app");
        assert!(entry.is_some(), "the theme in force carries no ground colour to compare");
        assert_eq!(entry_sheet.as_deref(), Some("omarchy"), "the section was not opened on a sheet");
        assert!(!cx.pending_style_reload, "opening the section asked for a style reload");
        assert!(!panel.tb_theme_stands, "the panel thinks an untouched builder is wearing a theme");
        assert!(!panel.tb_reading.is_empty(), "the section opened without saying how it reads");
        // A whole frame of it, and the screen is still the screen.
        panel.tb_settle(&mut cx, 1.0);
        assert_eq!(panel.tb_builder.rebuilds(), 0, "a frame of the open section installed a theme");
        assert_eq!(theme_color(&mut cx, "color_bg_app"), entry);
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("omarchy"));
    }

    /// A moved setting reaches the app after the settle, and once for the
    /// whole of a drag rather than once per pointer move.
    ///
    /// Every install is a module rebuild of some fifty milliseconds, and a
    /// drag reports a change per frame. The number counted is the builder's
    /// own, which only an install moves.
    #[test]
    fn a_moved_setting_reaches_the_app_after_the_settle_and_not_per_move() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");

        // Half a second of one thumb, reported a change per frame, with the
        // draw that would spend them after each -- and the hand's own pauses
        // in it, because a hand has them and they are what the app follows
        // on: a stroke, a hesitation long enough to be one, another stroke.
        // See `TB_QUIET`.
        const SPAN: f64 = 0.5;
        const FRAMES: u32 = 40;
        let mut now = 1.0;
        for step in 0..FRAMES {
            now += SPAN / f64::from(FRAMES);
            panel.tb_row_moved(BuildRow::Saturation, f64::from(step) * 2.5);
            panel.tb_saw_the_hand(now);
            panel.tb_settle(&mut cx, now);
            if step % 13 == 12 {
                // The hand rests. Nothing is moving, so this is where an
                // install can be spent without anybody seeing it.
                now += TB_QUIET * 2.0;
                panel.tb_saw_the_hand(now);
                panel.tb_settle(&mut cx, now);
            }
        }
        let during = panel.tb_builder.rebuilds();
        let most = (SPAN / EQ_SETTLE).ceil() as u32 + 1;
        assert!(
            during <= most,
            "a {} ms drag cost {during} module rebuilds",
            SPAN * 1000.0
        );
        assert!(during >= 1, "the drag never reached the app at all");
        assert!(during < FRAMES, "the drag installed once per pointer move");

        // ...and what the hand stopped on does not wait for the interval to
        // come round again: a drag that stopped twenty milliseconds short
        // must not leave the app a theme behind the rows.
        panel.tb_gesture_ended(BuildRow::Roundness, 14.0);
        panel.tb_settle(&mut cx, now);
        assert_eq!(
            panel.tb_builder.rebuilds(),
            during + 1,
            "the end of the gesture waited out an interval nobody asked it to"
        );
        assert!(!panel.tb_apply_due, "a move is still waiting after the gesture ended");
        assert!(!panel.tb_builder.is_dirty(), "the app is a theme behind what the rows read");
        the_build_reload_lands(&mut cx, &mut panel, now);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the drag never reached the app");
        assert!(panel.tb_theme_stands, "the panel does not know the app is wearing a built theme");
        assert_eq!(sheet_in_force(&mut cx), None, "a built theme stands on its base, not on a sheet");
        assert_eq!(
            theme_value(&mut cx, "corner_radius"),
            Some(14.0),
            "the roundness the hand stopped on never reached the theme"
        );
    }

    /// A palette with colour in it, and the app wearing the theme it makes.
    ///
    /// The house palette's background is a grey, which has no saturation to
    /// share, so with it the two background rows move NOTHING: the page stays
    /// the house page at either end of either slider and the built script
    /// never changes. A test of what a drag costs has to start from a palette
    /// whose rows actually build a different theme, or it measures a drag that
    /// had nothing to do.
    fn a_coloured_palette(cx: &mut Cx, panel: &mut Tweaker) {
        panel.tb_color_ended(3, 0x927550FF);
        panel.tb_color_ended(0, 0x3A7BD5FF);
        panel.tb_settle(cx, 0.5);
        the_build_reload_lands(cx, panel, 0.6);
    }

    /// A move under the hand works no theme out; the settle does.
    ///
    /// Deriving a theme costs about twelve milliseconds on a palette with
    /// colour in it -- most of a frame -- and a drag reports a move per
    /// frame, so a theme per move is a gesture that cannot keep up with the
    /// hand whatever else is done about it. Both drags are held to it, the
    /// section's own sliders and a colour popover's channel rows, because it
    /// is one fault and they were both paying it.
    #[test]
    fn a_move_works_out_no_theme_and_the_settle_works_out_the_one_it_installs() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        a_coloured_palette(&mut cx, &mut panel);

        // A slider under the hand.
        let derived = |panel: &Tweaker| {
            panel.tb_builder.built().map(|built| built.params) == Some(panel.tb_builder.params())
        };
        assert!(derived(&panel), "the settle left the theme owing before the drag began");
        panel.tb_row_moved(BuildRow::Lightness, 44.0);
        assert!(!derived(&panel), "the move worked the theme out instead of leaving it for the settle");
        assert_eq!(
            panel.tb_builder.params().lightness,
            0.44,
            "the move did not move the control it was reporting"
        );
        panel.tb_saw_the_hand(1.0);
        panel.tb_settle(&mut cx, 1.0 + TB_QUIET);
        assert!(derived(&panel), "the settle installed without working the theme out first");

        // And a channel row of a colour's popover, which reports the same way.
        the_build_reload_lands(&mut cx, &mut panel, 1.2);
        panel.tb_color_moving(0, 0x20B0A0FF);
        assert!(!derived(&panel), "a colour move worked the theme out under the hand");
        panel.tb_saw_the_hand(1.3);
        panel.tb_settle(&mut cx, 1.3 + EQ_SETTLE);
        assert!(derived(&panel), "the settle after a colour move installed a stale theme");
    }

    /// What the settle installs is what the old eager derive would have
    /// installed: the same theme, byte for byte. Moving WHEN the work is done
    /// must not move WHAT it comes to.
    #[test]
    fn the_theme_a_drag_settles_on_is_the_theme_it_always_was() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        a_coloured_palette(&mut cx, &mut panel);

        let mut now = 1.0;
        for step in 0..20 {
            now += 0.012;
            panel.tb_row_moved(BuildRow::Lightness, 30.0 + f64::from(step));
            panel.tb_saw_the_hand(now);
            panel.tb_settle(&mut cx, now);
        }
        now += 0.2;
        panel.tb_gesture_ended(BuildRow::Lightness, 49.0);
        panel.tb_settle(&mut cx, now);
        let settled = panel.tb_builder.built().expect("a theme after the gesture").clone();

        // The same settings, worked out the way they used to be: straight off
        // the parameters, with nothing deferred anywhere.
        let alone = crate::theme_builder::build(&panel.tb_builder.params());
        assert_eq!(settled.params, alone.params, "the drag settled on other settings than it ended on");
        assert_eq!(settled.script, alone.script, "the deferred derive built a different theme");
        assert_eq!(
            settled.readability, alone.readability,
            "the deferred derive came to a different reading"
        );
    }

    /// A stroke the hand does not break costs no install at all, and the
    /// first gap in it is where the theme lands.
    ///
    /// This is the whole of what makes a drag smooth. An install is a module
    /// rebuild and cannot be made cheap from here; what it can be is spent
    /// where nothing is moving, which is a pause, and never in the middle of
    /// one of the strokes it would be stuttering. See [`TB_QUIET`].
    #[test]
    fn an_unbroken_stroke_installs_nothing_and_the_pause_after_it_installs_once() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        a_coloured_palette(&mut cx, &mut panel);
        let was = panel.tb_builder.rebuilds();

        // Half a second of unbroken stroke, a move every frame.
        let mut now = 1.0;
        for step in 0..40 {
            now += 0.0125;
            panel.tb_row_moved(BuildRow::Lightness, 30.0 + f64::from(step) * 0.5);
            panel.tb_saw_the_hand(now);
            panel.tb_settle(&mut cx, now);
        }
        assert_eq!(
            panel.tb_builder.rebuilds(),
            was,
            "an unbroken stroke stopped to rebuild the module under the hand"
        );
        assert!(panel.tb_apply_due, "the stroke's moves were dropped rather than kept for the pause");

        // The hand rests, and the app catches up on the frame after.
        now += TB_QUIET * 2.0;
        panel.tb_saw_the_hand(now);
        panel.tb_settle(&mut cx, now);
        assert_eq!(
            panel.tb_builder.rebuilds(),
            was + 1,
            "the pause the hand left did not carry the theme to the app"
        );
        assert!(!panel.tb_apply_due, "the pause installed and still thinks it owes one");
    }

    /// Untouched controls are the house theme, and the house theme is not
    /// installed over a screen that may have been wearing something else.
    /// A setting moved and put back again is the same statement made twice.
    #[test]
    fn untouched_controls_install_nothing_and_a_setting_put_back_takes_the_theme_off() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");

        // The strongest thing short of moving something: a press-shaped
        // change, which asks for an install on the very next frame.
        panel.tb_built_changed();
        panel.tb_settle(&mut cx, 1.0);
        assert_eq!(panel.tb_builder.rebuilds(), 0, "untouched controls installed a theme");
        assert!(!cx.pending_style_reload, "untouched controls asked for a style reload");
        assert_eq!(theme_color(&mut cx, "color_bg_app"), entry);
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("omarchy"));

        // One setting out and back again. Out is a theme; back is the entry
        // theme, sheet and all, and not a house theme installed over it.
        panel.tb_gesture_ended(BuildRow::Lightness, 20.0);
        panel.tb_settle(&mut cx, 2.0);
        the_build_reload_lands(&mut cx, &mut panel, 2.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the setting never reached the app");
        panel.tb_row_cleared(BuildRow::Lightness);
        assert_eq!(
            panel.tb_builder.params().lightness,
            BuilderParams::house(true).lightness,
            "a click on the name did not put the setting back to the house value"
        );
        panel.tb_settle(&mut cx, 3.0);
        the_build_reload_lands(&mut cx, &mut panel, 3.0);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "putting the one setting back left the built theme on the app"
        );
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("omarchy"),
            "the entry theme came back without its sheet"
        );
        assert!(!panel.tb_theme_stands, "the panel still believes a built theme is standing");
    }

    /// Both doors out of the builder put the entry theme back: the fold, and
    /// walking off the tab. A built theme stands over the whole app rather
    /// than over the section that made it, so a section that folded away
    /// with one standing would leave somebody in a theme they cannot undo.
    #[test]
    fn either_door_out_of_the_build_puts_the_entry_theme_back() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        assert!(entry.is_some(), "the theme in force carries no ground colour to compare");

        // The fold.
        a_built_theme_in_force(&mut cx, &mut panel, 1.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the theme never reached the app");
        panel.toggle_theme_builder(&mut cx);
        the_build_reload_lands(&mut cx, &mut panel, 1.5);
        assert!(!panel.tb_open, "the section is still open");
        assert!(!panel.tb_apply_due, "a theme is still queued behind a closed section");
        assert!(panel.tb_reading.is_empty(), "the reading outlived the theme it read");
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("omarchy"),
            "the fold did not put the sheet back"
        );
        assert_eq!(theme_color(&mut cx, "color_bg_app"), entry, "the fold left the theme on the app");

        // The tab. The panel has to be ON the Theme tab for walking off it
        // to mean anything.
        panel.panel_tab = PanelTab::Theme;
        panel.toggle_theme_builder(&mut cx);
        assert!(panel.tb_builder.is_open());
        a_built_theme_in_force(&mut cx, &mut panel, 3.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the second theme never went in");
        panel.set_panel_tab(&mut cx, 0);
        the_build_reload_lands(&mut cx, &mut panel, 3.5);
        assert!(panel.panel_tab == PanelTab::Props, "the tab did not move");
        assert!(!panel.tb_open, "walking off the tab left the section open");
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("omarchy"),
            "walking off the tab did not put the sheet back"
        );
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "walking off the tab left the built theme standing over the whole app"
        );
    }

    /// The third door: the panel itself going off with the section open,
    /// which is the bridge's `/tweak?on=0` as well as the key. It is the
    /// widest of them -- there is no control left on the screen to take a
    /// built theme off with.
    #[test]
    fn the_panel_going_off_hands_the_built_theme_back() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        a_built_theme_in_force(&mut cx, &mut panel, 1.0);
        assert!(panel.tb_theme_stands, "the panel does not know the app is wearing a built theme");

        panel.cancel_interactions(&mut cx);
        the_build_reload_lands(&mut cx, &mut panel, 2.0);
        assert!(!panel.tb_open, "the panel went off with the section still open");
        assert!(!panel.tb_theme_stands, "the panel still believes a built theme is standing");
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "the panel went off and left the built theme over an app with no panel on it"
        );
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("omarchy"));
    }

    /// The two sections write to the one seam, so they take turns: opening
    /// either leaves the other, and each door hands its own theme back.
    ///
    /// Left to itself this is the fault that is invisible until it is
    /// expensive -- two open sections, each believing it installed what is
    /// on the screen, and whichever applies last quietly replacing the
    /// other's work.
    #[test]
    fn the_mix_and_the_builder_take_turns() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        let blend = theme_color(&mut cx, "color_bg_app");
        assert_ne!(blend, entry, "the mix never reached the app");

        // The builder opening takes the mix off and hands its theme back.
        panel.toggle_theme_builder(&mut cx);
        assert!(!panel.eq_open, "opening the builder left the mix open");
        assert!(panel.tb_builder.is_open(), "the builder was never entered");
        the_reload_lands_for_both(&mut cx, &mut panel, 1.5);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "opening the builder left the blend standing over the app"
        );
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("omarchy"));

        // A theme grown over the top, and then the mix opening takes THAT
        // off and hands the entry theme back.
        a_built_theme_in_force(&mut cx, &mut panel, 2.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the built theme never went in");
        panel.toggle_equalizer(&mut cx);
        assert!(!panel.tb_open, "opening the mix left the builder open");
        assert!(panel.eq_lab.is_open(), "the lab was never entered");
        the_reload_lands_for_both(&mut cx, &mut panel, 3.0);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "opening the mix left the built theme standing over the app"
        );
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("omarchy"),
            "the builder handed back a theme without its sheet"
        );
    }

    /// The surprise is reproducible: the same press from the same place is
    /// the same theme, because the seed walks rather than being read off a
    /// clock. And it leaves the page alone -- a button marked "surprise"
    /// that also turns a dark room white is a different button.
    ///
    /// The PLACE is the settings as well as the seed. A roll that leaves the
    /// words plain leaves the tint where it stood, so since the die rolls the
    /// words the same seed pressed over a different tint is a different theme
    /// -- rightly, since that tint is the person's -- and going back to the
    /// same place means putting the settings back too.
    #[test]
    fn the_builders_surprise_is_reproducible_and_keeps_the_page() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let dark = panel.tb_builder.params().dark();
        let place = panel.tb_builder.params();

        panel.tb_seed = 9;
        panel.tb_surprise();
        let once = panel.tb_builder.params();
        assert_ne!(once, BuilderParams::house(dark), "the surprise moved nothing at all");
        assert_eq!(once.dark(), dark, "the surprise turned the page over");

        panel.tb_surprise();
        let twice = panel.tb_builder.params();
        assert_ne!(twice, once, "the seed did not walk, so the button is one theme forever");

        // The same place again: the same two themes, in the same order.
        panel.tb_builder.set(place);
        panel.tb_seed = 9;
        panel.tb_surprise();
        assert_eq!(panel.tb_builder.params(), once, "the same press from the same place differed");
        panel.tb_surprise();
        assert_eq!(panel.tb_builder.params(), twice);
    }

    /// A saved theme with its own spacing is on the app after the reload that
    /// carries it, rungs and all, and comes off again with the next pick.
    ///
    /// It was not, once, and nothing failed. The tokens were landed after the
    /// reload and nowhere else, by which time every template had been built
    /// from the base: a theme saved at twice the spacing came back on screen
    /// at the library's sizes with the right number written in it, and the
    /// save-as test beside this one could not tell, because it read the
    /// numbers and the numbers were right.
    ///
    /// So what is read here is read after the RELOAD and before any landing:
    /// the global, which says the pins rode the seam, and a rung derived from
    /// it, which says the base was built again under them and not pinned over.
    #[test]
    fn a_picked_theme_with_its_own_spacing_rides_the_reload_onto_the_app() {
        use crate::theme_store::SavedTheme;
        use crate::theme_tokens::{Scheme, TokenValue};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        cx.with_vm(|vm| crate::desktop_style::uninstall(vm));
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        assert_eq!(theme_value(&mut cx, "space_2"), Some(6.0), "the library's own spacing moved");

        let mut roomy = SavedTheme::new("roomy", Scheme::Dark);
        roomy.overrides = vec![("space_factor".to_string(), TokenValue::Num(12.0))];
        crate::theme_store::save_in(&panel.themes_dir(), &roomy).expect("a theme in the store");
        panel.apply_saved_theme(&mut cx, "roomy");
        assert_eq!(panel.theme_saved(), Some("roomy"), "{}", panel.theme_msg);

        // The reload, and nothing after it: no live edit, no landing.
        assert!(std::mem::take(&mut cx.pending_style_reload), "the pick asked for no reload");
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        assert_eq!(theme_value(&mut cx, "space_factor"), Some(12.0), "the pins did not ride the reload");
        assert_eq!(theme_value(&mut cx, "space_2"), Some(12.0), "the rungs stayed where the library put them");

        // And the next pick takes it off: a theme that outlived the picker
        // naming another one would be a theme nobody could get out of.
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        assert_eq!(theme_value(&mut cx, "space_factor"), Some(6.0), "the saved theme outlived the pick");
    }

    /// The builder's colour popovers keep their claim on the pointer across
    /// the wipe that starts the rows' popups over -- each of the four.
    ///
    /// It did not, once. The builder is drawn in the head, ahead of the
    /// wipe, and wrote its rect straight into `open_popup`; the wipe then
    /// took it away before any event could read it. A press on the wheel
    /// folded the section header under the popover, two presses reset a
    /// token nobody had touched, and a spin scrolled the list behind. There
    /// was one colour control then and there are four now, so the claim is
    /// taken through a real draw with each of them open in turn: a park that
    /// only knew the first would leave three popovers the pointer falls
    /// through.
    #[test]
    fn the_builders_popover_outlives_the_wipe_that_starts_the_rows_over() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let rect = Rect { pos: dvec2(12.0, 80.0), size: dvec2(180.0, 160.0) };

        // What the head leaves behind on a frame with the popover up.
        panel.tb_popup = Some(rect);
        panel.popups_start_over();
        assert_eq!(panel.open_popup, Some(rect), "the wipe took the builder's popover with it");

        // The next frame the popover is shut, and nobody says so: the head
        // simply parks nothing. The claim has to lapse on its own.
        panel.popups_start_over();
        assert_eq!(panel.open_popup, None, "a popover that closed still holds the pointer");

        // And every one of the four parks its own, through the draw.
        let head = the_builder_drawn(&mut cx, &mut panel);
        let row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
        for (which, id) in TB_COLOR_IDS.iter().enumerate() {
            let control = row.child(*id).child(live_id!(tb_color));
            control.borrow_mut::<FabColorPick>().expect("a colour control").open_popover(&mut cx);
            panel.tb_color_opened = Some(which);
            // Twice: the popover measures itself as it is drawn, and the
            // head reads that measure on the frame after.
            draw_the_theme_head(&mut cx, &mut panel, &head);
            draw_the_theme_head(&mut cx, &mut panel, &head);
            let open = control.borrow::<FabColorPick>().expect("a colour control").popover_rect();
            assert!(open.size.x > 0.0, "the {} colour's popover never drew", TB_COLOR_NAMES[which]);
            assert_eq!(panel.tb_popup, Some(open), "the {} colour's popover was not parked", TB_COLOR_NAMES[which]);
            panel.popups_start_over();
            assert_eq!(panel.open_popup, Some(open), "the wipe took the {} colour's popover", TB_COLOR_NAMES[which]);
            control.borrow_mut::<FabColorPick>().expect("a colour control").close_popover(&mut cx, false);
        }
    }

    /// One popover at a time, whichever of the four opened last. A press
    /// opens one and the panel is told which; where two are up -- the press
    /// on a second square reached it before the first had shut -- the draw
    /// shuts the older, because only one rect can be parked for the rows and
    /// the other would be a popover the pointer goes straight through.
    #[test]
    fn only_one_of_the_builders_colour_popovers_is_up_at_a_time() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
        let control = |which: usize| row.child(TB_COLOR_IDS[which]).child(live_id!(tb_color));
        let is_open = |which: usize| control(which).borrow::<FabColorPick>().expect("a colour control").is_open();

        a_press_down_on(&mut cx, &mut panel, &head, &control(0));
        assert!(is_open(0), "a press on the primary did not open its popover");
        assert_eq!(panel.tb_color_opened, Some(0), "the panel was never told which popover opened");
        draw_the_theme_head(&mut cx, &mut panel, &head);

        // Two up at once: the draw shuts the one that is not the last.
        control(2).borrow_mut::<FabColorPick>().expect("a colour control").open_popover(&mut cx);
        panel.tb_color_opened = Some(2);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(is_open(2), "the draw shut the popover that opened last");
        assert!(!is_open(0), "the primary's popover is still up under the tertiary's");
        control(3).borrow_mut::<FabColorPick>().expect("a colour control").open_popover(&mut cx);
        panel.tb_color_opened = Some(3);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(is_open(3));
        assert!(!is_open(2), "two of the builder's popovers are up at once");
        // And a look is not an edit. A popover shut without a change still
        // reports its colour on the way out, and that report must not make
        // the palette on the controls somebody's own.
        let shown = control(1).borrow::<FabColorPick>().expect("a colour control").rgba();
        let uid = panel.tb_color_uids[1];
        let actions = cx.capture_actions(|cx| {
            cx.widget_action(WidgetUid(uid), FabColorPickAction::Ended(vec4(shown[0], shown[1], shown[2], shown[3])));
        });
        panel.handle_sidebar_actions(&mut cx, &actions);
        assert_eq!(panel.tb_builder.params().seeds, None, "opening and shutting a popover named a palette");
        assert!(!panel.tb_apply_due, "a look at a colour asked for an install");
    }

    /// A builder colour's popover holds the pointer while it is up, and lets
    /// go of it however the panel shuts it: the draw shutting an older one
    /// under a newer, the section folding, and the panel going off.
    ///
    /// The fold was the one that leaked. It shut the section's routes but
    /// not the popover, which stayed open under a body nobody drew, still
    /// holding the lock that turns every other hit in the app away.
    #[test]
    fn a_builder_colour_popover_lets_go_of_the_pointer_however_it_shuts() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
        let control = |which: usize| row.child(TB_COLOR_IDS[which]).child(live_id!(tb_color));
        let is_open = |which: usize| control(which).borrow::<FabColorPick>().expect("a colour control").is_open();
        let open = |cx: &mut Cx, panel: &mut Tweaker, which: usize| {
            control(which).borrow_mut::<FabColorPick>().expect("a colour control").open_popover(cx);
            panel.tb_color_opened = Some(which);
            assert!(cx.sweep_lock_area().is_some(), "the {} colour's popover never took the pointer", TB_COLOR_NAMES[which]);
        };

        open(&mut cx, &mut panel, 0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        open(&mut cx, &mut panel, 2);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(!is_open(0), "the draw left the older popover up");
        control(2).borrow_mut::<FabColorPick>().expect("a colour control").close_popover(&mut cx, false);
        assert_eq!(cx.sweep_lock_area(), None, "the popover the draw shut kept the pointer");

        open(&mut cx, &mut panel, 1);
        panel.toggle_theme_builder(&mut cx);
        assert!(!panel.tb_open, "the fold did not fold");
        assert!(!is_open(1), "the fold left the popover up under the folded section");
        assert_eq!(cx.sweep_lock_area(), None, "the fold left the pointer locked");

        panel.toggle_theme_builder(&mut cx);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        open(&mut cx, &mut panel, 3);
        panel.cancel_interactions(&mut cx);
        assert!(!is_open(3), "the panel went off with the popover up");
        assert_eq!(cx.sweep_lock_area(), None, "the panel went off and left the pointer locked");
    }

    /// A drag round a builder colour's hue ring reaches the ring, and keeps
    /// it through the install that lands in the middle of it.
    ///
    /// The press is the half that failed. Twelve o'clock on the ring lies
    /// over one of the palette chips, and the chip came first in the head,
    /// so it took the press and the wheel never heard of it; only presses
    /// that fell between the controls underneath moved a puck.
    ///
    /// The install is the half that was suspected and holds. The settle
    /// installs while the hand is still moving, and an install is a module
    /// rebuild and a redraw of the head the popover hangs off. The wheel
    /// holds the pointer by its drawn area, so a redraw that lost that area
    /// would leave the puck where the install caught it.
    #[test]
    fn a_drag_round_a_builder_colour_reaches_the_ring_and_outlives_the_install() {
        use std::cell::Cell;
        const WINDOW: WindowId = WindowId(1, 1);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let control = head
            .child(live_id!(tb_body))
            .child(live_id!(tb_seed_row))
            .child(TB_COLOR_IDS[0])
            .child(live_id!(tb_color));
        a_press_down_on(&mut cx, &mut panel, &head, &control);
        assert!(control.borrow::<FabColorPick>().expect("a colour control").is_open());
        // Twice, as the park test says: the head reads the popover's measure
        // on the frame after it drew. Then the wipe that hands it to the
        // event side.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        panel.popups_start_over();
        assert!(panel.open_popup.is_some(), "the builder's popover was never parked");
        let wheel = control.child(live_id!(wheel));
        let face = wheel.area().rect(&cx);
        assert!(face.size.x > 100.0, "the popover's wheel never drew");
        let size = face.size.x.min(face.size.y);
        let centre = face.pos + face.size * 0.5;
        let mid = (crate::fab_controls::RING_OUTER + crate::fab_controls::RING_INNER) * 0.5 * size;
        // Twelve, three, six and nine o'clock on the ring: hues 0, 1/4, 1/2, 3/4.
        let on_ring = |quarter: f64| {
            let a = quarter * std::f64::consts::FRAC_PI_2;
            centre + dvec2(a.sin() * mid, -a.cos() * mid)
        };
        let hue = |_: &Cx| wheel.borrow::<crate::fab_controls::FabColorWheel>().expect("a wheel").hsv()[0];
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        let send = |cx: &mut Cx, panel: &mut Tweaker, event: Event| {
            // The panel's own order: the popover's owner, and the sidebar
            // only where the popover did not take it.
            let actions = cx.capture_actions(|cx| {
                if !panel.popover_first(cx, &event, &mut Scope::empty()) {
                    head.handle_event(cx, &event, &mut Scope::empty());
                }
            });
            panel.handle_sidebar_actions(cx, &actions);
        };
        let move_to = |abs: Vec2d, time: f64| {
            Event::MouseMove(MouseMoveEvent {
                abs,
                lock_delta: Vec2d::default(),
                window_id: WINDOW,
                modifiers: KeyModifiers::default(),
                time,
                handled: Cell::new(Area::Empty),
            })
        };
        send(&mut cx, &mut panel, Event::MouseDown(MouseDownEvent {
            abs: on_ring(0.0),
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 2.0,
        }));
        send(&mut cx, &mut panel, move_to(on_ring(1.0), 2.1));
        assert!((hue(&cx) - 0.25).abs() < 0.01, "the ring never took the drag: hue {}", hue(&cx));
        assert!(panel.tb_apply_due, "a drag of the colour owed the app nothing");

        // The settle comes due in the middle of the drag, and its reload lands.
        let was = panel.tb_builder.rebuilds();
        panel.tb_settle(&mut cx, 10.0);
        assert_eq!(panel.tb_builder.rebuilds(), was + 1, "the settle never installed the colour");
        the_build_reload_lands(&mut cx, &mut panel, 10.0);
        // The panel's chrome is its own palette, not the theme's, so the
        // install does not rebuild the sidebar the popover lives in.
        panel.ensure_sidebar(&mut cx);
        let head_now = panel.sidebar.clone().expect("a sidebar").child(live_id!(theme_head));
        assert_eq!(head_now.widget_uid(), head.widget_uid(), "the install rebuilt the sidebar under the drag");
        draw_the_theme_head(&mut cx, &mut panel, &head);
        panel.popups_start_over();

        send(&mut cx, &mut panel, move_to(on_ring(2.0), 10.1));
        assert!(
            (hue(&cx) - 0.5).abs() < 0.01,
            "the puck stopped where the install caught it: hue {}",
            hue(&cx)
        );
        send(&mut cx, &mut panel, Event::MouseUp(MouseUpEvent {
            abs: on_ring(2.0),
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 10.2,
        }));
        cx.fingers.first_mouse_button = None;
    }
    /// A pointer the popover answers is not walked into the sidebar as well,
    /// and a click in a channel row's number box opens it for typing.
    ///
    /// The two are the same fact. The popover's owner lives inside the
    /// sidebar, so a second walk handed it the same press again; a captured
    /// area answers every `hits` call and marks nothing handled, so nothing
    /// downstream could tell the copy from a new press. A row reading two
    /// presses at one timestamp reads a double press, and the double press is
    /// what shut the editor the first delivery had just opened -- the box
    /// looked like a box, took the click, and did nothing.
    #[test]
    fn a_press_in_the_popover_is_delivered_once_and_the_number_box_opens() {
        use std::cell::Cell;
        const WINDOW: WindowId = WindowId(1, 1);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let control = head
            .child(live_id!(tb_body))
            .child(live_id!(tb_seed_row))
            .child(TB_COLOR_IDS[0])
            .child(live_id!(tb_color));
        a_press_down_on(&mut cx, &mut panel, &head, &control);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        panel.popups_start_over();
        let popup = panel.open_popup.expect("the builder's popover was never parked");

        // Inside the popover it answers, so the caller leaves the sidebar
        // alone; outside it does not, and the sidebar goes on being walked.
        let inside = popup.pos + popup.size * 0.5;
        let outside = dvec2(popup.pos.x - 40.0, popup.pos.y - 40.0);
        let at = |abs: Vec2d| {
            Event::MouseMove(MouseMoveEvent {
                abs,
                lock_delta: Vec2d::default(),
                window_id: WINDOW,
                modifiers: KeyModifiers::default(),
                time: 20.0,
                handled: Cell::new(Area::Empty),
            })
        };
        assert!(
            panel.popover_first(&mut cx, &at(inside), &mut Scope::empty()),
            "a pointer inside the popover was not taken by it, so the sidebar walks it too"
        );
        assert!(
            !panel.popover_first(&mut cx, &at(outside), &mut Scope::empty()),
            "a pointer outside the popover was swallowed by it"
        );

        // And the box really opens: a press and a release on the number, sent
        // the panel's own way, with the sidebar walked only where the popover
        // did not answer -- which is what the panel now does.
        let row = control
            .borrow::<FabColorPick>()
            .expect("a colour control")
            .channel_row(live_id!(num_r));
        let on_the_number = row
            .borrow::<FabValueInput>()
            .expect("an R row")
            .number_box_middle(&cx);
        assert!(on_the_number.x > 0.0, "the popover's R row never drew");
        let send = |cx: &mut Cx, panel: &mut Tweaker, event: &Event| {
            let actions = cx.capture_actions(|cx| {
                if !panel.popover_first(cx, event, &mut Scope::empty()) {
                    head.handle_event(cx, event, &mut Scope::empty());
                }
            });
            panel.handle_sidebar_actions(cx, &actions);
        };
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        let down = Event::MouseDown(MouseDownEvent {
            abs: on_the_number,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: std::cell::Cell::new(Area::Empty),
            time: 21.0,
        });
        send(&mut cx, &mut panel, &down);
        send(&mut cx, &mut panel, &Event::MouseUp(MouseUpEvent {
            abs: on_the_number,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 21.05,
        }));
        cx.fingers.first_mouse_button = None;
        assert!(
            row.borrow::<FabValueInput>().expect("an R row").is_editing(),
            "a click in the number box did not open it for typing"
        );
    }

    /// A hand carrying one of the builder's colours: down on a square, the
    /// moves, and the release (or Escape), each routed the panel's own way --
    /// the popover's owner, then the head -- and what came of each handed
    /// to the panel as a press is.
    struct Carry {
        at: Vec2d,
        time: f64,
        /// The press, kept so its capture can be let go after the release:
        /// with no event loop here nothing else ends it, and a square still
        /// holding the pointer would hear the next carry's moves as its own.
        down: Event,
        /// The square pressed. A frame drawn mid-carry moves the square to a
        /// new area and the capture with it, so the area the press was
        /// claimed by no longer names the capture, and the square's area as
        /// it is now has to be let go as well.
        which: usize,
    }

    impl Carry {
        const WINDOW: WindowId = WindowId(1, 1);

        fn send(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, event: &Event) {
            let actions = cx.capture_actions(|cx| {
                if !panel.popover_first(cx, event, &mut Scope::empty()) {
                    head.handle_event(cx, event, &mut Scope::empty());
                }
            });
            panel.handle_sidebar_actions(cx, &actions);
        }

        fn down(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, which: usize) -> Carry {
            let at = a_square_middle(cx, head, which);
            cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, Self::WINDOW));
            let down = Event::MouseDown(MouseDownEvent {
                abs: at,
                button: MouseButton::PRIMARY,
                window_id: Self::WINDOW,
                modifiers: KeyModifiers::default(),
                handled: std::cell::Cell::new(Area::Empty),
                time: 5.0,
            });
            Self::send(cx, panel, head, &down);
            Carry { at, time: 5.0, down, which }
        }

        fn move_to(&mut self, cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, at: Vec2d) {
            self.at = at;
            self.time += 0.05;
            Self::send(cx, panel, head, &Event::MouseMove(MouseMoveEvent {
                abs: at,
                lock_delta: Vec2d::default(),
                window_id: Self::WINDOW,
                modifiers: KeyModifiers::default(),
                time: self.time,
                handled: std::cell::Cell::new(Area::Empty),
            }));
        }

        fn escape(&mut self, cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef) {
            Self::send(cx, panel, head, &Event::KeyDown(KeyEvent {
                key_code: KeyCode::Escape,
                is_repeat: false,
                modifiers: KeyModifiers::default(),
                time: self.time,
            }));
        }

        fn up(self, cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef) {
            Self::send(cx, panel, head, &Event::MouseUp(MouseUpEvent {
                abs: self.at,
                button: MouseButton::PRIMARY,
                window_id: Self::WINDOW,
                modifiers: KeyModifiers::default(),
                time: self.time + 0.05,
            }));
            if let Event::MouseDown(e) = &self.down {
                let taken = e.handled.get();
                self.down.unhandle(cx, &taken);
            }
            let square = head
                .child(live_id!(tb_body))
                .child(live_id!(tb_seed_row))
                .child(TB_COLOR_IDS[self.which])
                .child(live_id!(tb_color))
                .area();
            self.down.unhandle(cx, &square);
            cx.fingers.first_mouse_button = None;
        }
    }

    fn a_square_middle(cx: &Cx, head: &WidgetRef, which: usize) -> Vec2d {
        let square = head
            .child(live_id!(tb_body))
            .child(live_id!(tb_seed_row))
            .child(TB_COLOR_IDS[which])
            .child(live_id!(tb_color))
            .area()
            .rect(cx);
        assert!(square.size.x > 0.0, "the {} colour was never drawn", TB_COLOR_NAMES[which]);
        square.pos + square.size * 0.5
    }

    /// The builder ready for a carry: a chip chosen and in force, so the
    /// four squares are four different colours and the strip has grown.
    fn a_builder_with_a_palette_on(cx: &mut Cx, panel: &mut Tweaker) -> WidgetRef {
        let head = the_builder_drawn(cx, panel);
        a_press_on_chip(cx, panel, &head, 1);
        the_palette_lands(cx, panel, 0.0);
        draw_the_theme_head(cx, panel, &head);
        let palette = panel.tb_builder.params().palette();
        for a in 0..4 {
            for b in a + 1..4 {
                assert_ne!(palette[a] | 0xFF, palette[b] | 0xFF, "two squares share a colour, so a trade of them tests nothing");
            }
        }
        head
    }

    /// A colour carried onto another square trades places with the colour
    /// there, and only those two move: the names over them are the roles and
    /// stay put. Nothing goes in while the colour is carried; the drop is a
    /// commit and goes in at once, and a trade that moved the primary grows
    /// the carousel from the new one.
    #[test]
    fn a_colour_carried_onto_another_square_trades_places_with_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let was = panel.tb_builder.params().palette();
        let offers = panel.tb_suggestions.clone();
        let rebuilt = panel.tb_builder.rebuilds();

        let mut hand = Carry::down(&mut cx, &mut panel, &head, 0);
        let over_the_tertiary = a_square_middle(&cx, &head, 2);
        let start = hand.at;
        hand.move_to(&mut cx, &mut panel, &head, dvec2(start.x + 10.0, start.y));
        assert_eq!(panel.tb_color_carried, Some(0), "a press that travelled did not carry the primary");
        assert_eq!(panel.tb_color_target, None, "the primary's own square is lit as a place to land");
        hand.move_to(&mut cx, &mut panel, &head, over_the_tertiary);
        assert_eq!(panel.tb_color_target, Some(2), "the square under the carried colour is not lit");
        let lit: Vec<bool> = TB_COLOR_IDS
            .iter()
            .map(|id| {
                head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(*id).child(live_id!(tb_color))
                    .borrow::<FabColorPick>().expect("a colour control").is_drop_target()
            })
            .collect();
        assert_eq!(lit, vec![false, false, true, false], "some square other than the one under the pointer is lit");
        draw_the_theme_head(&mut cx, &mut panel, &head);
        hand.move_to(&mut cx, &mut panel, &head, dvec2(over_the_tertiary.x, over_the_tertiary.y + 300.0));
        assert_eq!(panel.tb_color_target, None, "a pointer off the row lights a square");
        hand.move_to(&mut cx, &mut panel, &head, over_the_tertiary);
        assert!(!panel.tb_apply_due, "a colour still being carried asked for an install");
        assert_eq!(panel.tb_builder.params().palette(), was, "the palette moved before the drop");
        hand.up(&mut cx, &mut panel, &head);

        let now = panel.tb_builder.params().palette();
        assert_eq!(now, [was[2], was[1], was[0], was[3]], "the drop did not trade exactly the primary and the tertiary");
        assert_eq!(panel.tb_color_carried, None);
        assert_eq!(panel.tb_color_target, None, "the drop left a square lit");
        assert!(panel.tb_apply_due && panel.tb_apply_at_once, "the drop is waiting for a settle nobody is dragging");
        panel.tb_settle(&mut cx, 1.0);
        assert_eq!(panel.tb_builder.rebuilds(), rebuilt + 1, "the trade did not go in once");
        assert_eq!(panel.tb_builder.params().favourite, was[2], "the carousel is not grown from the new primary");
        assert_ne!(panel.tb_suggestions, offers, "a new primary left the carousel as it was");
        let square = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(TB_COLOR_IDS[0]).child(live_id!(tb_color));
        assert!(!square.borrow::<FabColorPick>().expect("a colour control").is_open(), "the drop opened a popover");
    }

    /// A trade carries the seed with the colour that was carried: the hand
    /// was working on it, so the row below follows it to the slot it lands
    /// in, and the slot it left -- which now holds somebody else's colour --
    /// does not keep it.
    #[test]
    fn a_trade_carries_the_seed_with_the_colour() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let was = panel.tb_builder.params().palette();
        let offers = panel.tb_suggestions.clone();

        let mut hand = Carry::down(&mut cx, &mut panel, &head, 1);
        let there = a_square_middle(&cx, &head, 2);
        hand.move_to(&mut cx, &mut panel, &head, dvec2(hand.at.x + 10.0, hand.at.y));
        hand.move_to(&mut cx, &mut panel, &head, there);
        hand.up(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_builder.params().palette(), [was[0], was[2], was[1], was[3]]);
        assert_eq!(panel.tb_chosen_index(), None, "a traded palette left the chip it started from outlined");
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Tertiary, "the seed did not go with the colour");
        assert_eq!(header_inks(&cx, &head), [false, false, true, false]);
        assert_ne!(panel.tb_suggestions, offers, "the row is still the primary's");
        let params = panel.tb_builder.params();
        assert_eq!(
            panel.tb_suggestions,
            all_suggestions_from(SeedSlot::Tertiary, params.palette()[2], &panel.tb_own_schemes, Schemes::RoundThePick)
        );
    }

    /// A press and release that does not travel still opens the colour's
    /// popover and trades nothing, and so does a wobble under the slop. A
    /// carry let go on its own square, off the row, or called off with
    /// Escape changes nothing and installs nothing.
    #[test]
    fn a_carry_that_lands_nowhere_changes_nothing_and_a_click_still_opens() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let was = panel.tb_builder.params().palette();
        let square = |which: usize| {
            head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(TB_COLOR_IDS[which]).child(live_id!(tb_color))
        };
        let is_open = |which: usize| square(which).borrow::<FabColorPick>().expect("a colour control").is_open();

        let hand = Carry::down(&mut cx, &mut panel, &head, 0);
        hand.up(&mut cx, &mut panel, &head);
        assert!(is_open(0), "a click on the primary no longer opens its popover");
        assert_eq!(panel.tb_color_opened, Some(0));
        square(0).borrow_mut::<FabColorPick>().expect("a colour control").close_popover(&mut cx, false);
        draw_the_theme_head(&mut cx, &mut panel, &head);

        let mut hand = Carry::down(&mut cx, &mut panel, &head, 1);
        hand.move_to(&mut cx, &mut panel, &head, dvec2(hand.at.x + 2.0, hand.at.y + 1.0));
        assert_eq!(panel.tb_color_carried, None, "a wobble under the slop carried");
        hand.up(&mut cx, &mut panel, &head);
        assert!(is_open(1), "a wobble under the slop did not open the popover");
        square(1).borrow_mut::<FabColorPick>().expect("a colour control").close_popover(&mut cx, false);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        panel.tb_apply_due = false;

        // Its own square, off the row, and Escape over another square.
        for how in ["home", "off", "escape"] {
            let mut hand = Carry::down(&mut cx, &mut panel, &head, 0);
            let home = hand.at;
            hand.move_to(&mut cx, &mut panel, &head, dvec2(home.x + 12.0, home.y));
            assert_eq!(panel.tb_color_carried, Some(0), "{how}: the carry never started");
            match how {
                "home" => hand.move_to(&mut cx, &mut panel, &head, home),
                "off" => hand.move_to(&mut cx, &mut panel, &head, dvec2(home.x, home.y + 300.0)),
                _ => {
                    let there = a_square_middle(&cx, &head, 3);
                    hand.move_to(&mut cx, &mut panel, &head, there);
                    assert_eq!(panel.tb_color_target, Some(3));
                    hand.escape(&mut cx, &mut panel, &head);
                    assert_eq!(panel.tb_color_carried, None, "Escape did not call the carry off");
                    assert_eq!(panel.tb_color_target, None, "Escape left a square lit");
                }
            }
            hand.up(&mut cx, &mut panel, &head);
            assert_eq!(panel.tb_builder.params().palette(), was, "{how}: a carry that landed nowhere moved a colour");
            assert!(!panel.tb_apply_due, "{how}: a carry that landed nowhere asked for an install");
            assert!((0..4).all(|w| !is_open(w)), "{how}: a carry opened a popover");
            draw_the_theme_head(&mut cx, &mut panel, &head);
        }
    }

    /// A carry begun on the square whose popover is up shuts the popover
    /// and leaves nothing holding the pointer, before or after the drop.
    #[test]
    fn a_carry_from_an_open_builder_popover_shuts_it_and_holds_no_lock() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let was = panel.tb_builder.params().palette();
        let square = |which: usize| {
            head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(TB_COLOR_IDS[which]).child(live_id!(tb_color))
        };
        let hand = Carry::down(&mut cx, &mut panel, &head, 0);
        hand.up(&mut cx, &mut panel, &head);
        assert!(square(0).borrow::<FabColorPick>().unwrap().is_open());
        draw_the_theme_head(&mut cx, &mut panel, &head);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(cx.sweep_lock_area().is_some(), "the popover never took the pointer");

        let mut hand = Carry::down(&mut cx, &mut panel, &head, 0);
        hand.move_to(&mut cx, &mut panel, &head, dvec2(hand.at.x + 12.0, hand.at.y));
        assert!(!square(0).borrow::<FabColorPick>().unwrap().is_open(), "the popover is up under the carry");
        assert_eq!(cx.sweep_lock_area(), None, "the carry left the popover's lock held");
        assert_eq!(panel.tb_color_carried, Some(0), "a press on the open square could not carry");
        let there = a_square_middle(&cx, &head, 1);
        hand.move_to(&mut cx, &mut panel, &head, there);
        assert_eq!(panel.tb_color_carried, Some(0), "the carry from the open square dropped at its edge");
        assert_eq!(panel.tb_builder.params().palette(), was, "the carry from the open square dropped at its edge");
        hand.up(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_builder.params().palette(), [was[1], was[0], was[2], was[3]]);
        assert!((0..4).all(|w| !square(w).borrow::<FabColorPick>().unwrap().is_open()), "two popovers, or one after a drop");
        assert_eq!(cx.sweep_lock_area(), None);
    }

    fn a_square_rect(cx: &Cx, head: &WidgetRef, which: usize) -> Rect {
        head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(TB_COLOR_IDS[which]).child(live_id!(tb_color)).area().rect(cx)
    }

    fn the_four_squares(cx: &Cx, head: &WidgetRef) -> [Rect; 4] {
        [0, 1, 2, 3].map(|which| a_square_rect(cx, head, which))
    }

    /// A point in insertion point `point`'s zone: the middle of the gap, or,
    /// with `on_band`, a tenth of a square into the neighbour after it (the
    /// one before it for the point after the last), so both halves of the
    /// zone are aimed at.
    fn an_insertion_point(cx: &Cx, head: &WidgetRef, point: usize, on_band: bool) -> Vec2d {
        let squares = the_four_squares(cx, head);
        let y = squares[0].pos.y + squares[0].size.y * 0.5;
        let right = |which: usize| squares[which].pos.x + squares[which].size.x;
        let x = match (point, on_band) {
            (0, false) => squares[0].pos.x - 1.0,
            (4, false) => right(3) + 1.0,
            (4, true) => right(3) - squares[3].size.x * 0.1,
            (_, false) => (right(point - 1) + squares[point].pos.x) * 0.5,
            (_, true) => squares[point].pos.x + squares[point].size.x * 0.1,
        };
        dvec2(x, y)
    }

    /// Which squares are lit as a place to trade with, and the bar the
    /// carried square stands, if any.
    fn what_the_row_shows(_cx: &Cx, head: &WidgetRef) -> (Vec<usize>, Vec<Rect>) {
        let picks: Vec<WidgetRef> = TB_COLOR_IDS
            .iter()
            .map(|id| head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(*id).child(live_id!(tb_color)))
            .collect();
        let lit: Vec<usize> = (0..4).filter(|w| picks[*w].borrow::<FabColorPick>().unwrap().is_drop_target()).collect();
        let bars: Vec<Rect> = picks.iter().filter_map(|p| p.borrow::<FabColorPick>().unwrap().insert_bar()).collect();
        (lit, bars)
    }

    /// A colour let go in a gap, in front of the first or after the last
    /// moves there, and every colour between its old place and the new one
    /// shifts one role to close up behind it. The names stay put. While it
    /// is carried the gap shows a bar and no square is lit; the drop goes in
    /// at once as the person's own palette, and the carousel is grown again
    /// only when the primary changed.
    #[test]
    fn a_colour_dropped_in_a_gap_moves_there_and_the_rest_close_up() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);

        // (carried, insertion point, the new order as old indices, why)
        let cases: [(usize, usize, [usize; 4], &str); 8] = [
            (3, 0, [3, 0, 1, 2], "the surface in front of the first is the primary, and the three it passed shift right"),
            (0, 4, [1, 2, 3, 0], "the primary after the last is the surface, and the other three shift left"),
            (0, 2, [1, 0, 2, 3], "the primary between the secondary and the tertiary is the secondary"),
            (0, 3, [1, 2, 0, 3], "the primary between the tertiary and the surface is the tertiary"),
            (3, 1, [0, 3, 1, 2], "the surface between the primary and the secondary is the secondary"),
            (1, 3, [0, 2, 1, 3], "the secondary between the tertiary and the surface is the tertiary"),
            (2, 0, [2, 0, 1, 3], "the tertiary in front of the first is the primary"),
            (1, 4, [0, 2, 3, 1], "the secondary after the last is the surface"),
        ];
        for (round, (from, point, order, why)) in cases.into_iter().enumerate() {
            let was = panel.tb_builder.params().palette();
            let rebuilt = panel.tb_builder.rebuilds();
            panel.tb_apply_due = false;
            panel.tb_suggest_due = false;
            let mut hand = Carry::down(&mut cx, &mut panel, &head, from);
            hand.move_to(&mut cx, &mut panel, &head, dvec2(hand.at.x + 10.0, hand.at.y));
            assert_eq!(panel.tb_color_carried, Some(from), "{why}: the carry never started");
            let there = an_insertion_point(&cx, &head, point, round % 2 == 1);
            hand.move_to(&mut cx, &mut panel, &head, there);
            assert_eq!(panel.tb_color_insert, Some(point), "{why}: the gap under the pointer is not the one marked");
            assert_eq!(panel.tb_color_target, None, "{why}: a square is lit over a gap");
            let (lit, bars) = what_the_row_shows(&cx, &head);
            assert!(lit.is_empty(), "{why}: squares {lit:?} lit over a gap");
            assert_eq!(bars.len(), 1, "{why}: {} insertion bars over one gap", bars.len());
            draw_the_theme_head(&mut cx, &mut panel, &head);
            assert!(!panel.tb_apply_due, "{why}: a colour still being carried asked for an install");
            assert_eq!(panel.tb_builder.params().palette(), was, "{why}: the palette moved before the drop");
            hand.up(&mut cx, &mut panel, &head);

            let now = panel.tb_builder.params().palette();
            assert_eq!(now, order.map(|old| was[old]), "{why}");
            assert_eq!((panel.tb_color_carried, panel.tb_color_insert), (None, None), "{why}: the drop left the carry marked");
            assert!(what_the_row_shows(&cx, &head).1.is_empty(), "{why}: the bar outlived the drop");
            assert!(panel.tb_apply_due && panel.tb_apply_at_once, "{why}: the drop is waiting for a settle nobody is dragging");
            // The seed goes with the colour that was carried, wherever the
            // move put it: see `the_seed_follows_the_square_the_hand_touched`.
            let landed = order.iter().position(|old| *old == from).expect("the carried colour is somewhere");
            assert_eq!(panel.tb_seed_slot, SeedSlot::ALL[landed], "{why}: the seed did not follow the colour");
            assert_eq!(panel.tb_chosen_index(), None, "{why}: a reordered palette left its chip outlined");
            the_palette_lands(&mut cx, &mut panel, 1.0 + round as f64);
            assert_eq!(panel.tb_builder.rebuilds(), rebuilt + 1, "{why}: the move did not go in once");
            draw_the_theme_head(&mut cx, &mut panel, &head);
        }
    }

    /// The two insertion points on either side of a colour's own square
    /// would put it back where it is: they mark nothing, and a drop there
    /// changes nothing and installs nothing.
    #[test]
    fn the_gaps_beside_a_colours_own_square_change_nothing() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let was = panel.tb_builder.params().palette();
        panel.tb_apply_due = false;
        for from in 0..4 {
            for point in [from, from + 1] {
                for on_band in [false, true] {
                    let mut hand = Carry::down(&mut cx, &mut panel, &head, from);
                    hand.move_to(&mut cx, &mut panel, &head, dvec2(hand.at.x + 10.0, hand.at.y));
                    let there = an_insertion_point(&cx, &head, point, on_band);
                    hand.move_to(&mut cx, &mut panel, &head, there);
                    let how = format!("square {from}, point {point}, band {on_band}");
                    assert_eq!((panel.tb_color_target, panel.tb_color_insert), (None, None), "{how}: a drop that changes nothing is marked");
                    assert_eq!(what_the_row_shows(&cx, &head), (vec![], vec![]), "{how}");
                    hand.up(&mut cx, &mut panel, &head);
                    assert_eq!(panel.tb_builder.params().palette(), was, "{how}: the order moved");
                    assert!(!panel.tb_apply_due, "{how}: a drop that changed nothing asked for an install");
                    draw_the_theme_head(&mut cx, &mut panel, &head);
                }
            }
        }
    }

    /// The colours row is its lock and the four squares, and the four share
    /// everything the lock leaves: the seed picker that ended the row is
    /// gone, and the die has gone up into the Colours row with the switch.
    ///
    /// The lock is at the FRONT, so nothing stands after the four and the
    /// zone after the last square still runs to the row's own edge -- which
    /// is what the drop zones are measured against.
    ///
    /// Seen failing while both still stood at the end of this row, where the
    /// four shared what was left of it and the zone after the last square had
    /// to stop short of the picker's edge.
    #[test]
    fn the_four_squares_share_the_colours_row() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let body = head.child(live_id!(tb_body));
        let row = body.child(live_id!(tb_seed_row)).area().rect(&cx);
        let squares = the_four_squares(&cx, &head);
        assert!(row.size.x > 0.0);
        // Equal widths, and between them they cover the row but for the gaps.
        let widest = squares.iter().fold(0.0f64, |most, at| most.max(at.size.x));
        let narrowest = squares.iter().fold(f64::INFINITY, |least, at| least.min(at.size.x));
        assert!(widest - narrowest <= 1.0, "the four squares are not equals: {squares:?}");
        let covered: f64 = squares.iter().map(|at| at.size.x).sum();
        // What the lock leaves, less the three gaps between the squares.
        let lock = the_lock_face(&head, BuildLock::Palette, false).area().rect(&cx);
        assert!(lock.size.x > 0.0, "the row's lock drew nothing");
        let theirs = row.size.x - (lock.pos.x + lock.size.x - row.pos.x);
        assert!(covered > theirs - 20.0, "the four share only {covered} of the {theirs} the lock leaves");
        assert!(squares[0].pos.x >= lock.pos.x + lock.size.x - 0.5, "the first square stands in front of the lock");
        let last = squares[3];
        assert!(last.pos.x + last.size.x >= row.pos.x + row.size.x - 2.0, "something still stands after the four");
        // And the die and the switch are up in the Colours row.
        let count_row = body.child(live_id!(tb_count_row));
        for id in [live_id!(tb_adjust), live_id!(tb_random)] {
            assert!(count_row.child(id).area().rect(&cx).size.x > 0.0, "the Colours row is missing a control");
        }
    }

    /// Swept across the whole row a point at a time, the carry shows one
    /// thing or nothing: a lit square or a bar, never both. The bar stands
    /// in a gap and touches no square, and the zones come in the row's
    /// order with a fifth of each square going to the gap beside it.
    #[test]
    fn the_insertion_bar_and_the_lit_square_are_never_shown_together() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let squares = the_four_squares(&cx, &head);
        let row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).area().rect(&cx);
        let y = squares[0].pos.y + squares[0].size.y * 0.5;

        let mut hand = Carry::down(&mut cx, &mut panel, &head, 1);
        hand.move_to(&mut cx, &mut panel, &head, dvec2(hand.at.x + 10.0, hand.at.y));
        let mut seen: Vec<Option<TbDrop>> = Vec::new();
        let mut x = squares[0].pos.x - 30.0;
        while x < row.pos.x + row.size.x + 10.0 {
            hand.move_to(&mut cx, &mut panel, &head, dvec2(x, y));
            let (lit, bars) = what_the_row_shows(&cx, &head);
            assert!(lit.is_empty() || bars.is_empty(), "at {x} square {lit:?} is lit and a bar stands");
            assert!(lit.len() <= 1 && bars.len() <= 1, "at {x}: {lit:?} lit, {} bars", bars.len());
            for bar in &bars {
                for (which, square) in squares.iter().enumerate() {
                    assert!(!bar.intersects(*square), "at {x} the bar {bar:?} runs into square {which} {square:?}");
                }
                assert!(bar.size.y > squares[0].size.y, "the bar is no taller than the squares");
            }
            let shown = match (panel.tb_color_target, panel.tb_color_insert) {
                (Some(_), Some(_)) => panic!("at {x} the carry is both a trade and a move"),
                (Some(to), None) => Some(TbDrop::Swap(to)),
                (None, Some(point)) => Some(TbDrop::Insert(point)),
                (None, None) => None,
            };
            assert_eq!(lit.first().copied(), panel.tb_color_target, "at {x} the lit square is not the marked one");
            assert_eq!(bars.len(), panel.tb_color_insert.iter().count(), "at {x} the bar does not follow the marked gap");
            if seen.last() != Some(&shown) {
                seen.push(shown);
            }
            x += 1.0;
        }
        hand.up(&mut cx, &mut panel, &head);
        use TbDrop::*;
        assert_eq!(
            seen,
            // Its own square and the gaps either side of it are one
            // stretch of nothing.
            vec![None, Some(Insert(0)), Some(Swap(0)), None, Some(Swap(2)), Some(Insert(3)), Some(Swap(3)), Some(Insert(4)), None],
            "the zones across the row, carrying the secondary"
        );

        // A fifth of a square to the gap: just inside it is still the gap,
        // just past it is the square.
        let w = squares[2].size.x;
        let top = squares[0].pos.y;
        assert_eq!(tb_drop_zone(&squares, top, row.pos.x + row.size.x, 0, dvec2(squares[2].pos.x + w * 0.19, y)), Some(Insert(2)));
        assert_eq!(tb_drop_zone(&squares, top, row.pos.x + row.size.x, 0, dvec2(squares[2].pos.x + w * 0.21, y)), Some(Swap(2)));
        assert_eq!(tb_drop_zone(&squares, top, row.pos.x + row.size.x, 0, dvec2(squares[1].pos.x + squares[1].size.x - w * 0.19, y)), Some(Insert(2)));
        assert_eq!(tb_drop_zone(&squares, top, row.pos.x + row.size.x, 0, dvec2(squares[2].pos.x + w * 0.5, y + 40.0)), None, "below the row is a drop");
    }

    /// A press on the colour popover where it hangs over the app is the
    /// popover's, and so is the rest of a drag that began there, wherever
    /// the pointer goes before it is let go.
    ///
    /// Only a MOVE inside the popover's rect used to count. The press that
    /// starts a drag on the wheel went to picking, so it selected the app
    /// widget under the popover instead; a drag that did start (over the
    /// panel's half) stopped dead once the pointer slipped off the popover's
    /// edge over the app, because those moves went to the hover pick. The
    /// hue ring comes within a dozen points of that edge.
    #[test]
    fn a_drag_that_starts_on_the_popover_stays_the_popovers() {
        let rect = Rect { pos: dvec2(100.0, 80.0), size: dvec2(244.0, 420.0) };
        let inside = dvec2(120.0, 200.0);
        let outside = dvec2(60.0, 200.0);
        let mut s = TweakSession::default();
        s.popup = Some(rect);

        assert!(s.popover_takes(PointerKind::Move, inside), "a hover over the popover went to the pick");
        assert!(!s.popover_takes(PointerKind::Move, outside), "a hover off the popover was kept from the pick");
        assert!(s.popover_takes(PointerKind::Down, inside), "a press on the popover went to the pick");
        assert!(s.popover_takes(PointerKind::Move, outside), "the drag stopped at the popover's edge");
        assert!(s.popover_takes(PointerKind::Up, outside), "the release of the popover's drag went to the pick");
        // Let go, the pointer is the app's again off the popover.
        assert!(!s.popover_takes(PointerKind::Move, outside), "the popover kept the pointer after the release");
        // A press on the app is the app's, and so is its drag across the
        // popover's release.
        assert!(!s.popover_takes(PointerKind::Down, outside), "a press on the app went to the popover");
        assert!(!s.popover_takes(PointerKind::Up, inside), "a release over the popover took a press it never had");
        // A popover that shut while held lets the pointer go with it.
        assert!(s.popover_takes(PointerKind::Down, inside));
        s.popup = None;
        assert!(!s.popover_takes(PointerKind::Move, outside), "a shut popover still holds the pointer");
    }

    /// A press on the fold opens a section that really draws.
    ///
    /// The whole of this panel is fixed slots shown and hidden, and a DSL
    /// name resolves at run time: a misspelt slot compiles, passes every
    /// test that only asks what the Rust did, and draws nothing. So the
    /// press is taken the whole way a hand takes it and the answer is read
    /// off the RECTANGLES -- every control the section is made of has one.
    #[test]
    fn a_press_on_the_build_fold_opens_a_section_that_draws() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        head.set_visible(&mut cx, true);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let fold = head.child(live_id!(theme_pick_row)).child(live_id!(tb_fold));
        assert!(!fold.is_empty(), "the fold is not in the picker row");

        one_press_on(&mut cx, &mut panel, &head, &fold);
        assert!(panel.tb_open, "the press never reached the fold");
        assert!(panel.tb_builder.is_open(), "the section is open over a builder that is not");
        draw_the_theme_head(&mut cx, &mut panel, &head);

        let body = head.child(live_id!(tb_body));
        let seed_row = body.child(live_id!(tb_seed_row));
        let rows = body.child(live_id!(tb_rows));
        let mut drawn: Vec<(&str, WidgetRef)> = vec![
            ("tb_random", body.child(live_id!(tb_count_row)).child(live_id!(tb_random))),
            ("tb_adjust", body.child(live_id!(tb_count_row)).child(live_id!(tb_adjust))),
            ("tb_read", body.child(live_id!(tb_read))),
        ];
        for which in BuildRow::ALL {
            drawn.push((which.label(), rows.child(which.line()).child(which.slot())));
        }
        for (which, id) in TB_COLOR_IDS.iter().enumerate() {
            drawn.push((TB_COLOR_NAMES[which], seed_row.child(*id).child(live_id!(tb_color))));
            drawn.push(("a colour's name", seed_row.child(*id).child(live_id!(tb_color_name))));
        }
        for (name, widget) in drawn {
            let rect = widget.area().rect(&mut cx);
            assert!(
                rect.size.x > 0.0 && rect.size.y > 0.0,
                "`{name}` drew nothing: the section is a list of names that resolve to air"
            );
        }
        // ...and every route into it was captured, which is the other half
        // of the same draw: a control that draws and is routed by no uid is
        // a control attached to nothing.
        assert!(panel.tb_color_uids.iter().all(|uid| *uid != 0), "a colour control has no route");
        assert!(panel.tb_random_uid != 0);
        assert!(panel.tb_row_uids.iter().all(|uid| *uid != 0), "a slider row has no route");

        // Folding shuts every one of them, or a uid left standing routes a
        // press meant for something else.
        one_press_on(&mut cx, &mut panel, &head, &fold);
        assert!(!panel.tb_open, "the second press did not fold the section");
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_color_uids, [0; 4]);
        assert_eq!(panel.tb_random_uid, 0);
        assert_eq!(panel.tb_row_uids, [0; BuildRow::ALL.len()]);
    }

    /// A real slider row, pressed on its own track, reaching the builder.
    ///
    /// The routing is the point, as it is for every control in this panel: a
    /// slider that draws, hovers and drags is still attached to nothing if
    /// its uid never reached the panel, and nothing on the screen says so.
    #[test]
    fn a_press_on_a_builder_row_reaches_the_builder() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        head.set_visible(&mut cx, true);
        panel.tb_open = true;
        cx.with_vm(|vm| panel.tb_builder.enter(vm));
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let row = head
            .child(live_id!(tb_body))
            .child(live_id!(tb_rows))
            .child(live_id!(tb_saturation_row))
            .child(live_id!(tb_saturation));

        let before = panel.tb_builder.params().saturation;
        one_press_on(&mut cx, &mut panel, &head, &row);
        let after = panel.tb_builder.params().saturation;
        assert_ne!(after, before, "the press never reached the builder");
        // The saturation opens at its top, so a press anywhere on the track
        // lands left of the thumb.
        assert!(after < before, "the thumb landed left of where it was and the setting went up");
        assert!(panel.tb_apply_due, "a moved setting owes the app an install and asked for none");
    }

    /// The rows say what they do, in the order the headings over them name,
    /// and a click on each name puts that one setting back where the house
    /// theme of the appearance in force has it.
    ///
    /// The saturation's house is its TOP -- the palette's own background
    /// colour -- and it only ever takes colour out; the lightness goes back
    /// to its own half's page and never turns a dark theme light; and the
    /// text contrast's track is the page's own range, written on every draw,
    /// because a track over a fixed range would offer ratios the page cannot
    /// give and a thumb that stands on a number the engine then clamps away.
    #[test]
    fn the_builders_rows_say_what_they_do_and_reset_to_their_own_house() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let rows = head.child(live_id!(tb_body)).child(live_id!(tb_rows));
        let names: Vec<String> = BuildRow::ALL
            .iter()
            .map(|which| rows.child(which.line()).child(which.slot()).as_fab_slider().borrow().expect("a slider row").label().to_string())
            .collect();
        assert_eq!(
            names,
            ["Saturation", "Lightness", "Text size", "Text variation", "Text contrast", "Text tint", "Spacing", "Roundness"],
            "the rows do not say what they do"
        );
        // The headings are over the rows they name: the splash's own order.
        let src = include_str!("tweaker.rs");
        let block = &src[src.find("tb_rows := View {").expect("the rows are declared")..];
        let at = |needle: &str| block.find(needle).unwrap_or_else(|| panic!("`{needle}` is not in the rows"));
        assert!(at("text: \"Surface\"") < at("tb_saturation :=") && at("tb_lightness :=") < at("text: \"Text\""));
        assert!(at("text: \"Text\"") < at("tb_font_size :=") && at("tb_text_tint :=") < at("text: \"Shape\""));
        // The tint is under the picker that turns it on, and both are under
        // the contrast: a control above the thing it depends on is a control
        // read in the wrong order.
        assert!(at("tb_text_contrast :=") < at("tb_text_color_row :=") && at("tb_text_color_row :=") < at("tb_text_tint :="));
        assert!(at("text: \"Shape\"") < at("tb_spacing :="));

        let house = BuilderParams::house(panel.tb_builder.params().dark());
        assert_eq!(house.saturation, 1.0, "the saturation's default is not its top");
        let contrast = rows.child(BuildRow::TextContrast.line()).child(BuildRow::TextContrast.slot()).as_fab_slider();
        assert_eq!(contrast.range(), house.text_contrast_range(), "the text contrast's track is not the page's range");
        assert!((contrast.value() - house.text_contrast).abs() < 1e-9, "the text contrast row is not on the house ratio");

        // The page moved to the dark end: the range is the new page's.
        panel.tb_gesture_ended(BuildRow::Lightness, 0.0);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let params = panel.tb_builder.params();
        assert_eq!(contrast.range(), params.text_contrast_range(), "the track kept the last page's range");
        assert_ne!(params.text_contrast_range(), house.text_contrast_range(), "the page moved and its range did not");

        // Each row out and back by its name.
        panel.tb_gesture_ended(BuildRow::Saturation, 10.0);
        panel.tb_gesture_ended(BuildRow::TextContrast, 9.0);
        for which in BuildRow::ALL {
            panel.tb_row_cleared(which);
        }
        let back = panel.tb_builder.params();
        assert_eq!(back.saturation, 1.0, "the saturation's name did not put it back at the top");
        assert_eq!(back.lightness, house.lightness, "the lightness went back somewhere other than its own page");
        assert!(back.dark() == house.dark(), "putting the lightness back turned the appearance over");
        assert!((back.text_contrast - house.text_contrast).abs() < 1e-9, "the text contrast did not go back");

        // And in the light half the lightness goes back to the LIGHT page.
        across_the_middle(&mut panel);
        panel.tb_gesture_ended(BuildRow::Lightness, 99.0);
        panel.tb_row_cleared(BuildRow::Lightness);
        let light = panel.tb_builder.params();
        assert_eq!(light.dark(), !house.dark(), "the lightness's name turned the appearance back over");
        assert_eq!(light.lightness, BuilderParams::house(!house.dark()).lightness);
    }

    /// A chip is four squares, and stays four squares: its width is its own
    /// and not a share of the sidebar, and it is four times as tall. And the
    /// fourth square is the palette's background colour itself, the colour
    /// the seeds name, not the greyed page -- a chip whose fourth colour was
    /// a dark grey was read as a palette of three.
    #[test]
    fn a_chip_is_four_squares_and_its_fourth_is_the_background_colour() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        // A colour with a hue, so that its background colours are colours.
        panel.tb_color_ended(0, 0xD0_40_80_FF);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let row = the_carousel(&head).area().rect(&mut cx);
        for index in 0..panel.tb_suggestions.len() {
            let rect = a_chip_in_view(&mut cx, &mut panel, &head, index);
            assert!(
                (rect.size.y - 4.0 * rect.size.x).abs() < 0.5,
                "chip {index} is {} by {}, which is not four squares",
                rect.size.x,
                rect.size.y
            );
            assert!(
                rect.pos.x >= row.pos.x - 0.5 && rect.pos.x + rect.size.x <= row.pos.x + row.size.x + 0.5,
                "chip {index} was shown outside the carousel's window"
            );
            let offer = &panel.tb_suggestions[index];
            assert_eq!(offer.colors[3], offer.seeds.background, "chip {index}'s fourth square is not its background colour");
        }
    }

    /// The panel, its sidebar and the theme head drawn once with the builder
    /// open: what every test of the strip starts from.
    fn the_builder_drawn(cx: &mut Cx, panel: &mut Tweaker) -> WidgetRef {
        panel.ensure_sidebar(cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        head.set_visible(cx, true);
        panel.toggle_theme_builder(cx);
        assert!(panel.tb_open, "the section never opened");
        draw_the_theme_head(cx, panel, &head);
        head
    }

    /// What a press on the strip asked for, taken the whole way to the
    /// screen: the install, and the module rebuild that carries it. A draw
    /// with an install still owed reads the clock, which a bare test `Cx`
    /// has never started.
    fn the_palette_lands(cx: &mut Cx, panel: &mut Tweaker, now: f64) {
        panel.tb_settle(cx, now);
        the_build_reload_lands(cx, panel, now);
    }

    /// The builder's carousel of palettes, as the panel addresses it, and the
    /// strip that holds it between its two arrows.
    fn the_strip(head: &WidgetRef) -> WidgetRef {
        head.child(live_id!(tb_body)).child(live_id!(tb_strip))
    }

    fn the_carousel(head: &WidgetRef) -> WidgetRef {
        the_strip(head).child(live_id!(tb_carousel))
    }

    /// The arrow at one end of the row: back, or on.
    fn the_arrow(head: &WidgetRef, forward: bool) -> WidgetRef {
        the_strip(head).child(if forward { live_id!(tb_strip_next) } else { live_id!(tb_strip_prev) })
    }

    fn carousel_scroll(head: &WidgetRef) -> f64 {
        the_carousel(head).borrow::<FabPaletteCarousel>().expect("a carousel").scroll()
    }

    fn carousel_chosen(head: &WidgetRef) -> Option<usize> {
        the_carousel(head).borrow::<FabPaletteCarousel>().expect("a carousel").chosen()
    }

    /// Whether chip `index` is on the screen whole, not cut by the edge.
    fn a_chip_shown_whole(cx: &mut Cx, head: &WidgetRef, index: usize) -> bool {
        the_carousel(head)
            .borrow::<FabPaletteCarousel>()
            .expect("a carousel")
            .chip_rect(cx, index)
            .is_some_and(|rect| (rect.size.x - 22.0).abs() < 0.5)
    }

    /// Where chip `index` stands on the screen, with the carousel moved by as
    /// little as it takes to show it whole -- which is what a hand does
    /// before it presses a chip it cannot yet see.
    fn a_chip_in_view(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, index: usize) -> Rect {
        let carousel = the_carousel(head);
        carousel.borrow_mut::<FabPaletteCarousel>().expect("a carousel").show_chip(cx, index);
        draw_the_theme_head(cx, panel, head);
        let row = carousel.borrow::<FabPaletteCarousel>().expect("a carousel");
        let rect = row.chip_rect(cx, index).unwrap_or_else(|| {
            panic!(
                "chip {index} is not on the screen after it was shown: {} chips, scrolled {}, window {:?}",
                row.len(),
                row.scroll(),
                carousel.area().rect(cx)
            )
        });
        drop(row);
        assert!((rect.size.x - 22.0).abs() < 0.5, "chip {index} is still cut by the edge after it was shown");
        rect
    }

    /// A press on chip `index`, taken the whole way a hand takes it.
    fn a_press_on_chip(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, index: usize) {
        let rect = a_chip_in_view(cx, panel, head, index);
        one_press_at(cx, panel, head, rect.pos + rect.size * 0.5);
    }

    /// A press that travels before it is let go: down at `from`, through
    /// the move a hand makes, up at `to`. What came of it is handed to the
    /// panel, as a press is; the actions are returned so a test can say
    /// that a drag asked for nothing.
    fn a_drag_on(cx: &mut Cx, panel: &mut Tweaker, root: &WidgetRef, from: Vec2d, to: Vec2d) -> Vec<Action> {
        use std::cell::Cell;
        const WINDOW: WindowId = WindowId(1, 1);
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        let down = Event::MouseDown(MouseDownEvent {
            abs: from,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 1.0,
        });
        let mut actions = cx.capture_actions(|cx| root.handle_event(cx, &down, &mut Scope::empty()));
        // The cycle a real press is followed by: `set_key_focus` only
        // records the request, and the focus moves on the cycle that runs
        // once the press's actions have gone out. A press on the carousel
        // sends none -- the pick is the release's -- and a cycle with no
        // action in it never runs, so one that means nothing carries it.
        cx.action(FabPaletteCarouselAction::None);
        cx.handle_actions();
        for (step, at) in [from + (to - from) * 0.5, to].into_iter().enumerate() {
            let moved = Event::MouseMove(MouseMoveEvent {
                abs: at,
                lock_delta: Vec2d::default(),
                window_id: WINDOW,
                modifiers: KeyModifiers::default(),
                handled: Cell::new(Area::Empty),
                time: 1.1 + step as f64 * 0.1,
            });
            actions.extend(cx.capture_actions(|cx| root.handle_event(cx, &moved, &mut Scope::empty())));
        }
        let up = Event::MouseUp(MouseUpEvent {
            abs: to,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 1.4,
        });
        actions.extend(cx.capture_actions(|cx| root.handle_event(cx, &up, &mut Scope::empty())));
        cx.fingers.first_mouse_button = None;
        panel.handle_sidebar_actions(cx, &actions);
        actions
    }

    /// A wheel or trackpad delta over a point.
    fn a_scroll_over(cx: &mut Cx, panel: &mut Tweaker, root: &WidgetRef, at: Vec2d, dx: f64, dy: f64) {
        use std::cell::Cell;
        use crate::event::{ScrollEvent, ScrollPhase};
        let scroll = Event::Scroll(ScrollEvent {
            window_id: WindowId(1, 1),
            scroll: dvec2(dx, dy),
            abs: at,
            modifiers: KeyModifiers::default(),
            handled_x: Cell::new(false),
            handled_y: Cell::new(false),
            is_mouse: dx == 0.0,
            time: 2.0,
            phase: ScrollPhase::Changed,
        });
        let actions = cx.capture_actions(|cx| root.handle_event(cx, &scroll, &mut Scope::empty()));
        panel.handle_sidebar_actions(cx, &actions);
    }

    /// The palettes' colours as the carousel is handed them.
    fn chips_of(offer: &Suggestion) -> [Vec4f; 4] {
        offer.colors.map(|packed| {
            let rgba = rgba_of(packed);
            vec4(rgba[0], rgba[1], rgba[2], rgba[3])
        })
    }

    /// The carousel draws every palette on offer, left to right in the
    /// engine's order, and its route shuts with the section.
    ///
    /// Read off the RECTANGLES and off the chips' own colours, for the reason
    /// every test of this panel is read that way: a DSL name resolves at run
    /// time, so a misspelt control compiles, passes anything that only asks
    /// what the Rust did, and draws air.
    #[test]
    fn the_carousel_draws_every_palette_and_folds_away_with_the_section() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _ = crate::makepad_draw::makepad_platform::shader_error::take();
        let head = the_builder_drawn(&mut cx, &mut panel);
        // A shader that will not compile is not drawn at all, and the box it
        // was going to paint is still claimed: the rectangles below would
        // all pass over a row of holes. The chip's face is the one shader in
        // this section, so it is named rather than asked after -- the note
        // is one slot the whole process shares.
        let noted = crate::makepad_draw::makepad_platform::shader_error::take().unwrap_or_default();
        assert!(
            !noted.contains("FabPaletteChip"),
            "the chip's face did not compile, so the carousel is a row of empty boxes: {noted}"
        );
        let count = panel.tb_suggestions.len();
        let carousel = the_carousel(&head);
        let row = carousel.area().rect(&mut cx);
        assert!(row.size.x > 0.0 && row.size.y > 0.0, "the carousel drew nothing");
        assert_ne!(panel.tb_carousel_uid, 0, "the carousel draws and is routed nowhere");
        assert_eq!(
            carousel.borrow::<FabPaletteCarousel>().expect("a carousel").len(),
            count,
            "the carousel holds some other number of palettes than are on offer"
        );
        // More than the window holds, or none of what follows is about a row
        // that scrolls -- and the last of them is off the screen at the start.
        assert!(
            (count as f64) * 25.0 > row.size.x + 25.0,
            "the house favourite offers {count} palettes, which the window holds whole"
        );
        assert!(
            carousel.borrow::<FabPaletteCarousel>().expect("a carousel").chip_rect(&mut cx, count - 1).is_none(),
            "the last palette is on the screen before the row has moved"
        );
        // Every one of them, in turn: on the screen whole once shown, one
        // chip's pitch along from the one before it, and wearing its own
        // palette's colours -- four black bands is what a chip nobody wrote
        // to looks like.
        for index in 0..count {
            let rect = a_chip_in_view(&mut cx, &mut panel, &head, index);
            let along = rect.pos.x - row.pos.x + carousel_scroll(&head);
            assert!(
                (along - index as f64 * 25.0).abs() < 0.5,
                "chip {index} stands {along} along the row, out of its place"
            );
            let showing = carousel
                .borrow::<FabPaletteCarousel>()
                .expect("a carousel")
                .chip_colors(index)
                .expect("a chip for every palette");
            assert_eq!(
                showing,
                chips_of(&panel.tb_suggestions[index]),
                "chip {index} is showing a palette that is not the one it stands for"
            );
        }
        // Nothing under it but the settings: no line naming the palette or
        // counting the row, only the section's own spacing between the
        // carousel's floor and the first heading.
        let rows = head.child(live_id!(tb_body)).child(live_id!(tb_rows)).area().rect(&mut cx);
        let between = rows.pos.y - (row.pos.y + row.size.y);
        assert!(
            (0.0..=4.0).contains(&between),
            "{between} points stand between the carousel and the settings: a line is still under the row"
        );

        // Folded, and its route shut: a uid left standing routes a press
        // meant for whatever stands there instead.
        panel.toggle_theme_builder(&mut cx);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_carousel_uid, 0);
    }

    /// A press on a chip, taken the whole way a hand takes it, puts that
    /// palette on the controls and the app wears it once.
    #[test]
    fn a_press_on_a_palette_reaches_the_builder_and_installs_once() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let offered = panel.tb_suggestions[2].clone();
        // The background and text rows moved first, so that a chip that put
        // any of them back would be caught: from the house settings a chip
        // that reset them would change nothing anybody could see.
        panel.tb_gesture_ended(BuildRow::Saturation, 30.0);
        panel.tb_gesture_ended(BuildRow::Lightness, 20.0);
        panel.tb_gesture_ended(BuildRow::TextContrast, 7.0);
        panel.tb_settle(&mut cx, 0.0);
        the_build_reload_lands(&mut cx, &mut panel, 0.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let before = panel.tb_builder.params();

        a_press_on_chip(&mut cx, &mut panel, &head, 2);
        assert_eq!(
            panel.tb_builder.params().seeds,
            Some(offered.seeds),
            "the press never reached the builder, or reached it without the palette's companions"
        );
        // A chip is a palette, and the rows a palette does not name stay
        // where the person put them -- the text contrast here, and the
        // colour they picked. The two SURFACE rows are the exception and the
        // ruling: the chip's fourth colour is the page, so they move onto
        // it. See `a_palette_moves_the_surface_rows_onto_its_own_colour`.
        assert_eq!(panel.tb_builder.params().text_contrast, before.text_contrast, "the chip moved the text contrast");
        assert_eq!(panel.tb_builder.params().favourite, before.favourite, "the chip moved the colour picked");
        assert_eq!(panel.tb_chosen_index(), Some(2), "the chip that was pressed is not the one marked");
        // A press and not a drag: it does not wait out the settle.
        assert!(panel.tb_apply_at_once, "the palette is waiting for a settle nobody is dragging");
        let was = panel.tb_builder.rebuilds();
        panel.tb_settle(&mut cx, 0.5);
        assert_eq!(panel.tb_builder.rebuilds(), was + 1, "the palette never went on the app");
        // And the frame after it installs nothing more.
        panel.tb_settle(&mut cx, 1.0);
        assert_eq!(panel.tb_builder.rebuilds(), was + 1, "the palette went in twice");
        // Nor does the panel write the rows back from anywhere but the
        // settings: drawn again, every row still reads what it read.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let rows = head.child(live_id!(tb_body)).child(live_id!(tb_rows));
        for which in [BuildRow::TextContrast] {
            let reads = rows.child(which.line()).child(which.slot()).as_fab_slider().value();
            assert!(
                (reads - which.shown(&before)).abs() < 1e-9,
                "the {} row reads {reads} after a chip, where it read {}",
                which.label(),
                which.shown(&before)
            );
        }

        // What a person's spacing is worth: a palette is a palette, and the
        // dimensions they set are not part of it.
        assert_eq!(
            panel.tb_builder.params().spacing,
            BuilderParams::house(panel.tb_builder.params().dark()).spacing,
            "picking a palette moved the spacing"
        );
    }

    /// What a row HOLDS, as the settings store it: what a lock promises to
    /// leave where it is.
    ///
    /// Nine of them hold one number. The tenth holds the palette, which is
    /// how many colours there are and which colours they are, so the answer
    /// cannot be a number and is the two of them together.
    ///
    /// The text contrast is read raw rather than through `BuildRow::shown`,
    /// which clamps it to what the page it will be written on allows. The
    /// page moves under a roll, and a lock is a promise about the SETTING;
    /// what a moved page then allows is that row's own older rule.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Held {
        Number(f64),
        Palette(usize, [u32; 4]),
    }

    fn what_a_lock_holds(which: BuildLock, params: &BuilderParams) -> Held {
        match which {
            BuildLock::Row(BuildRow::TextContrast) => Held::Number(params.text_contrast),
            BuildLock::Row(row) => Held::Number(row.shown(params)),
            BuildLock::TextColor => Held::Number(params.text_color.map_or(-1.0, |slot| slot.index() as f64)),
            BuildLock::Palette => Held::Palette(params.color_count, params.chosen_palette()),
        }
    }

    /// Everything a gesture left owed, spent: the install and the module
    /// rebuild that carries it. A draw with an install still owed reads the
    /// clock, which a bare test `Cx` has never started, so a test that moves
    /// the engine by hand and then draws has to come through here.
    fn the_builder_settles(cx: &mut Cx, panel: &mut Tweaker) {
        panel.tb_settle(cx, 0.0);
        if std::mem::take(&mut cx.pending_style_reload) {
            cx.pending_live_edit_request = false;
            cx.with_vm(|vm| vm.with_reload(crate::script_mod));
            panel.tb_module_rebuilt();
            panel.tb_settle(cx, 0.0);
        }
    }

    /// The lock at the head of a row, and one of its two faces. Nine of the
    /// rows are inside `tb_rows` and the palette's is not: `lock_in` is what
    /// knows that.
    fn the_lock_face(head: &WidgetRef, which: BuildLock, locked: bool) -> WidgetRef {
        which.lock_in(&head.child(live_id!(tb_body))).child(TB_LOCK_FACES[usize::from(locked)])
    }

    /// THE SURF COLOUR IS THE PAGE. Choosing a palette puts its fourth
    /// colour on the two Surface rows -- all of its saturation, and its own
    /// lightness -- so the theme the chip builds opens AS that palette's
    /// page and the person tunes away from it rather than towards it.
    ///
    /// Seen failing before the ruling, where a chip left both rows exactly
    /// where a hand had dragged them: a palette pressed at a saturation of
    /// 30 built a page with under a third of its colour in it, and nothing
    /// on the screen said why.
    #[test]
    fn a_palette_moves_the_surface_rows_onto_its_own_colour() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        // Both rows dragged well away first, so that a chip which moved
        // neither would be caught.
        panel.tb_gesture_ended(BuildRow::Saturation, 30.0);
        panel.tb_gesture_ended(BuildRow::Lightness, 20.0);
        panel.tb_settle(&mut cx, 0.0);
        the_build_reload_lands(&mut cx, &mut panel, 0.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let before = panel.tb_builder.params();

        a_press_on_chip(&mut cx, &mut panel, &head, 2);
        let params = panel.tb_builder.params();
        let surface = params.palette()[SeedSlot::Surface.index()];
        let (saturation, lightness) = surface_sliders(surface, params.dark());
        assert_eq!(params.saturation, saturation, "the chip left the saturation where the hand had it");
        assert_eq!(params.lightness, lightness, "the chip left the lightness where the hand had it");
        assert_ne!(params.lightness, before.lightness, "the palette asked for the page that was already on");
        // The two rows say so on the screen as well.
        the_builder_settles(&mut cx, &mut panel);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        for which in [BuildRow::Saturation, BuildRow::Lightness] {
            let reads = the_row(&head, which).as_fab_slider().value();
            assert!(
                (reads - which.shown(&params)).abs() < 1e-9,
                "the {} row reads {reads} and the settings hold {}",
                which.label(),
                which.shown(&params)
            );
        }
    }

    /// A colour put on the Surf square by hand takes the two Surface rows
    /// with it, and the page they then ask for is that colour exactly --
    /// the round trip `theme_builder` proves over the whole axis, on the
    /// panel's own controls.
    ///
    /// The other three squares do not move the rows: they are accents, and
    /// the page only ever moves out of THEIR way.
    #[test]
    fn a_colour_put_on_the_surf_square_takes_the_surface_rows_with_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        panel.tb_gesture_ended(BuildRow::Saturation, 30.0);
        panel.tb_gesture_ended(BuildRow::Lightness, 45.0);
        // A colour a dark page can actually be: a deep blue.
        let asked = 0x101C33FFu32;
        panel.tb_color_ended(SeedSlot::Surface.index(), asked);
        let params = panel.tb_builder.params();
        assert_eq!(params.palette()[SeedSlot::Surface.index()] | 0xFF, asked);
        assert_eq!(
            crate::theme_builder::asked_page(&params),
            asked,
            "the page the two rows ask for is not the colour that was put on the square"
        );
        // An accent moves neither row.
        let (saturation, lightness) = (params.saturation, params.lightness);
        panel.tb_color_ended(SeedSlot::Primary.index(), 0xE8730CFF);
        let params = panel.tb_builder.params();
        assert_eq!(params.saturation, saturation, "the primary moved the saturation");
        assert_eq!(params.lightness, lightness, "the primary moved the lightness");
        let _ = head;
    }

    /// A LOCKED ROW IS LEFT WHERE IT IS. Walked over all ten of them: with
    /// the lock on, the die and a palette off the carousel leave that row
    /// exactly where it stood, and every other row goes where it would have
    /// gone anyway.
    ///
    /// The tenth is the row of colour squares, and what it holds is the
    /// palette whole: how many colours there are AND the four colours
    /// themselves, byte for byte. Seen failing before the die rolled the
    /// count at all, and again with the count rolled and the colours left
    /// free, where a lock the operator asked for held half of what he said
    /// it holds.
    ///
    /// The same roll twice, from the same settings and the same seed, is
    /// what makes the last half an assertion rather than a hope: the die is
    /// reproducible on purpose.
    ///
    /// Two rows are moved by the die and not by a palette: the text colour,
    /// which a roll draws, and the text tint, which a roll draws with it
    /// when the colour lands on a slot. From these settings the seed rolls
    /// both, so their locks are proved the same way as the rest; the four
    /// ways the two locks combine have a test of their own.
    ///
    /// Seen failing with no locks at all, where the die moved every row it
    /// had ever moved.
    #[test]
    fn a_locked_row_is_left_alone_by_the_die_and_by_a_palette() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        // Settings no row is at its house value on, so that a gesture
        // putting a row back to the house would be caught as a move.
        panel.tb_gesture_ended(BuildRow::Saturation, 42.0);
        panel.tb_gesture_ended(BuildRow::Lightness, 21.0);
        panel.tb_gesture_ended(BuildRow::TextContrast, 7.5);
        panel.tb_gesture_ended(BuildRow::Spacing, 9.0);
        panel.tb_gesture_ended(BuildRow::Roundness, 7.0);
        panel.tb_gesture_ended(BuildRow::FontSize, 12.0);
        panel.tb_gesture_ended(BuildRow::FontContrast, 3.5);
        panel.tb_text_color_chosen(Some(SeedSlot::Tertiary));
        panel.tb_gesture_ended(BuildRow::TextTint, 55.0);
        let start = panel.tb_builder.params();
        let rolled_on = |panel: &mut Tweaker, locked: Option<usize>, seed: u64| -> BuilderParams {
            panel.tb_builder.set(start);
            panel.tb_locks = [false; BuildLock::ALL.len()];
            if let Some(at) = locked {
                panel.tb_locks[at] = true;
            }
            panel.tb_seed = seed;
            panel.tb_surprise();
            panel.tb_builder.params()
        };
        // A press that rolls the words onto another slot, and so moves the
        // text colour and the tint as well as everything else: two presses
        // in three leave the words plain, so the first seed that does not is
        // the one taken. At four colours, the count these settings hold, so
        // that the tertiary the words start on is still a slot a held text
        // colour can stay on; and one where the words move off it with the
        // palette held as well, since the held colours are not the rolled
        // ones and a slot that is a grey in them is not offered, which can
        // share the third roll out differently.
        let seed = (0..200u64)
            .find(|seed| {
                let roll = rolled_on(&mut panel, None, *seed);
                let held = rolled_on(&mut panel, Some(the_palette_lock()), *seed);
                roll.color_count == 4
                    && roll.text_color.is_some_and(|slot| Some(slot) != start.text_color)
                    && roll.text_tint != start.text_tint
                    && held.text_color.is_some_and(|slot| Some(slot) != start.text_color)
            })
            .expect("no press in 200 rolled the words onto another slot at four colours");
        let rolled = |panel: &mut Tweaker, locked: Option<usize>| rolled_on(panel, locked, seed);
        let chipped = |panel: &mut Tweaker, locked: Option<usize>| -> BuilderParams {
            panel.tb_builder.set(start);
            panel.tb_locks = [false; BuildLock::ALL.len()];
            if let Some(at) = locked {
                panel.tb_locks[at] = true;
            }
            panel.tb_chip_pressed(2);
            panel.tb_builder.params()
        };
        let loose_roll = rolled(&mut panel, None);
        let loose_chip = chipped(&mut panel, None);
        for (at, which) in BuildLock::ALL.iter().enumerate() {
            let held = what_a_lock_holds(*which, &start);
            let tight_roll = rolled(&mut panel, Some(at));
            assert_eq!(what_a_lock_holds(*which, &tight_roll), held, "the die moved {} with its lock on", which.label());
            let tight_chip = chipped(&mut panel, Some(at));
            assert_eq!(what_a_lock_holds(*which, &tight_chip), held, "a palette moved {} with its lock on", which.label());
            // And the lock did not spread: every other row the gesture
            // moves is still moved. Not to the same number, necessarily --
            // the contrast a roll draws is drawn for the page the roll
            // landed on, so holding the lightness hands the next row a
            // different question -- but away from where it stood.
            for other in BuildLock::ALL.iter().filter(|other| *other != which) {
                let stood = what_a_lock_holds(*other, &start);
                // One exception, and it is the ruling followed through:
                // the two Surface rows move under a chip because they
                // FOLLOW the Surf colour, and with the palette held that
                // colour did not change, so there is nothing to follow.
                // They are not locked -- the die still rolls them below --
                // they simply have no reason to move.
                let follows_the_surf = matches!(which, BuildLock::Palette)
                    && matches!(other, BuildLock::Row(BuildRow::Saturation) | BuildLock::Row(BuildRow::Lightness));
                if what_a_lock_holds(*other, &loose_roll) != stood {
                    assert_ne!(
                        what_a_lock_holds(*other, &tight_roll),
                        stood,
                        "{}'s lock held {} as well",
                        which.label(),
                        other.label()
                    );
                }
                if what_a_lock_holds(*other, &loose_chip) != stood && !follows_the_surf {
                    assert_ne!(
                        what_a_lock_holds(*other, &tight_chip),
                        stood,
                        "{}'s lock held {} as well, under a palette",
                        which.label(),
                        other.label()
                    );
                }
            }
            // Unlocked, the same gesture from the same settings moves it,
            // which is what says the lock is what held it. Every row now,
            // the text colour and the tint included: the die rolls the words.
            assert_ne!(
                what_a_lock_holds(*which, &loose_roll),
                held,
                "the die leaves {} alone with no lock on it, so the lock proves nothing",
                which.label()
            );
            if matches!(
                which,
                BuildLock::Row(BuildRow::Saturation) | BuildLock::Row(BuildRow::Lightness) | BuildLock::Palette
            ) {
                assert_ne!(
                    what_a_lock_holds(*which, &loose_chip),
                    held,
                    "a palette leaves {} alone with no lock on it, so the lock proves nothing",
                    which.label()
                );
            }
        }
        let _ = head;
    }

    /// A LOCK NEVER STOPS THE PERSON. With every row locked, a drag, a
    /// release, a click on the row's name and a press on the track all
    /// still move it: a lock is about what happens to a row nobody has a
    /// hand on.
    #[test]
    fn a_locked_row_still_moves_under_the_hand() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        panel.tb_locks = [true; BuildLock::ALL.len()];
        draw_the_theme_head(&mut cx, &mut panel, &head);
        panel.tb_row_moved(BuildRow::Roundness, 13.0);
        assert_eq!(panel.tb_builder.params().roundness, 13.0, "a locked row refused a drag");
        panel.tb_gesture_ended(BuildRow::Roundness, 11.0);
        assert_eq!(panel.tb_builder.params().roundness, 11.0, "a locked row refused a release");
        panel.tb_row_cleared(BuildRow::Roundness);
        let house = BuilderParams::house(panel.tb_builder.params().dark());
        assert_eq!(panel.tb_builder.params().roundness, house.roundness, "a locked row refused its own name");
        // And the picker on the locked text colour row still chooses.
        panel.tb_text_color_chosen(Some(SeedSlot::Secondary));
        assert_eq!(panel.tb_builder.params().text_color, Some(SeedSlot::Secondary), "a locked picker refused a choice");
        // A real press on the track of a locked row, taken the whole way.
        the_builder_settles(&mut cx, &mut panel);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let before = panel.tb_builder.params().saturation;
        let track = the_row(&head, BuildRow::Saturation).area().rect(&cx);
        one_press_at(
            &mut cx,
            &mut panel,
            &head,
            dvec2(track.pos.x + track.size.x * 0.6, track.pos.y + track.size.y * 0.5),
        );
        assert_ne!(panel.tb_builder.params().saturation, before, "a press on a locked row's track moved nothing");
    }

    /// THE TWO WORD LOCKS, in all four of their cases, through the panel's
    /// own lock path: the die pressed a hundred times from the same settings
    /// with each combination of the Text colour and Text tint locks on.
    ///
    /// - Neither: the colour rolls, None two times in three; a named slot
    ///   brings a tint inside `ROLLED_TINT`, and None leaves the tint the
    ///   hand set.
    /// - Colour held on a slot, tint free: the colour never moves and the
    ///   tint rolls on every press, because that colour is a slot. Held on
    ///   None, the tint never moves: a strength of no colour is nothing on
    ///   the screen and the row is off.
    /// - Colour free, tint held: the tint never moves and the colour still
    ///   rolls. Held at nought, the colour only ever rolls None, since a slot
    ///   at a strength of nought is a roll nobody could see.
    /// - Both: neither moves.
    ///
    /// Seen failing before the die rolled the words, where every case held
    /// both rows because nothing moved them at all -- the free rows too.
    #[test]
    fn the_text_colour_and_tint_locks_hold_each_on_its_own() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _head = the_builder_drawn(&mut cx, &mut panel);
        let lock_of = |which: BuildLock| BuildLock::ALL.iter().position(|one| *one == which).expect("a lock");
        let color_lock = lock_of(BuildLock::TextColor);
        let tint_lock = lock_of(BuildLock::Row(BuildRow::TextTint));
        let (least, most) = crate::theme_builder::ROLLED_TINT;
        // Every press from `start` with the two locks as given.
        let presses = |panel: &mut Tweaker, start: BuilderParams, hold_color: bool, hold_tint: bool| {
            (0..100u64)
                .map(|seed| {
                    panel.tb_builder.set(start);
                    panel.tb_locks = [false; BuildLock::ALL.len()];
                    panel.tb_locks[color_lock] = hold_color;
                    panel.tb_locks[tint_lock] = hold_tint;
                    panel.tb_seed = seed;
                    panel.tb_surprise();
                    panel.tb_builder.params()
                })
                .collect::<Vec<_>>()
        };
        // The primary, because it is the one slot every count chooses: a held
        // colour on any other can be taken to None by a roll of the count,
        // which is the palette lock's to stop and not this one's.
        let base = panel.tb_builder.params();
        let on_a_slot = BuilderParams { text_color: Some(SeedSlot::Primary), text_tint: 0.55, ..base };
        let plain = BuilderParams { text_color: None, text_tint: 0.55, ..base };
        let plain_at_nought = BuilderParams { text_color: None, text_tint: 0.0, ..base };

        // Neither held.
        let rolls = presses(&mut panel, plain, false, false);
        let named = rolls.iter().filter(|roll| roll.text_color.is_some()).count();
        assert!((20..=50).contains(&named), "{named} of 100 free presses named a slot");
        for roll in &rolls {
            match roll.text_color {
                None => assert_eq!(roll.text_tint, 0.55, "a plain roll moved the tint the hand set"),
                Some(_) => assert!((least..=most).contains(&roll.text_tint), "a named slot at a tint of {}", roll.text_tint),
            }
        }

        // Colour held on a slot, tint free: the tint rolls on every press.
        let rolls = presses(&mut panel, on_a_slot, true, false);
        let mut tints = Vec::new();
        for roll in &rolls {
            assert_eq!(roll.text_color, Some(SeedSlot::Primary), "the die moved a held text colour");
            assert!((least..=most).contains(&roll.text_tint), "a held slot rolled a tint of {}", roll.text_tint);
            if !tints.contains(&roll.text_tint) {
                tints.push(roll.text_tint);
            }
        }
        assert!(tints.len() > 10, "a free tint under a held slot rolled only {tints:?}");
        // Colour held on None, tint free: nothing moves.
        for roll in presses(&mut panel, plain, true, false) {
            assert_eq!((roll.text_color, roll.text_tint), (None, 0.55), "a held None let the tint roll");
        }

        // Colour free, tint held: the colour rolls and the tint stays.
        let rolls = presses(&mut panel, on_a_slot, false, true);
        assert!(rolls.iter().any(|roll| roll.text_color.is_none()), "a free colour never rolled None");
        assert!(
            rolls.iter().any(|roll| roll.text_color.is_some_and(|slot| slot != SeedSlot::Primary)),
            "a free colour never rolled another slot"
        );
        for roll in &rolls {
            assert_eq!(roll.text_tint, 0.55, "the die moved a held tint");
        }
        // Held at nought: nothing a slot could show, so every roll is None.
        for roll in presses(&mut panel, plain_at_nought, false, true) {
            assert_eq!((roll.text_color, roll.text_tint), (None, 0.0), "a tint held at nought let a slot be rolled");
        }

        // Both held.
        for start in [on_a_slot, plain] {
            for roll in presses(&mut panel, start, true, true) {
                assert_eq!((roll.text_color, roll.text_tint), (start.text_color, start.text_tint), "both held and one moved");
            }
        }
    }

    /// THE TEXT COLOUR STILL ROLLS UNDER THE PALETTE LOCK, among what the
    /// HELD count offers. Held at two colours the picker offers None, the
    /// primary and the surface, so those three are what the die draws --
    /// whatever count the roll itself came up with, which the lock puts
    /// back -- and the secondary and the tertiary, derived at two, never
    /// come up.
    ///
    /// So the third of the presses that name a slot splits evenly between
    /// those two. Seen failing with the words taken from the theme the
    /// engine drew, where the slot was chosen among what the ROLLED count
    /// offered and the held count then took anything it derives back to
    /// None: the surface came up about half as often as the primary, since
    /// a roll of one colour never offers it, and None more than two times
    /// in three.
    #[test]
    fn the_words_roll_among_what_the_held_count_offers() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _head = the_builder_drawn(&mut cx, &mut panel);
        // Two chosen colours, both with a hue to give.
        let base = panel.tb_builder.params().with_palette([0x2A7DE1FF, 0x3C8A5AFF, 0xE8730CFF, 0x3A2A55FF]);
        let start = BuilderParams { color_count: 2, ..base };
        assert!(start.gives_the_words_a_hue(SeedSlot::Primary) && start.gives_the_words_a_hue(SeedSlot::Surface));
        let mut seen = Vec::new();
        let (mut plain, mut primary, mut surface) = (0, 0, 0);
        for seed in 0..600u64 {
            panel.tb_builder.set(start);
            panel.tb_locks = [false; BuildLock::ALL.len()];
            panel.tb_locks[the_palette_lock()] = true;
            panel.tb_seed = seed;
            panel.tb_surprise();
            let params = panel.tb_builder.params();
            assert_eq!(params.color_count, 2, "the palette lock let the count roll");
            match params.text_color {
                None => plain += 1,
                Some(slot) => {
                    assert!(slot.chosen_at(2), "seed {seed} rolled {slot:?}, which two colours derive");
                    match slot {
                        SeedSlot::Primary => primary += 1,
                        _ => surface += 1,
                    }
                    if !seen.contains(&slot) {
                        seen.push(slot);
                    }
                }
            }
        }
        seen.sort_by_key(|slot| slot.index());
        assert_eq!(seen, vec![SeedSlot::Primary, SeedSlot::Surface], "the held count's slots did not both come up");
        // Two in three is 400 of 600 and each slot 100, give or take a few
        // tens: the bars are some three spreads of a fair sample wide.
        assert!((370..=430).contains(&plain), "{plain} of 600 presses under the palette lock were plain");
        assert!(primary > 70 && surface > 70, "the primary came up {primary} times and the surface {surface}");
    }

    /// Where the lock in front of the colour squares stands in
    /// `BuildLock::ALL`, which is the index into `Tweaker::tb_locks`.
    fn the_palette_lock() -> usize {
        BuildLock::ALL
            .iter()
            .position(|one| *one == BuildLock::Palette)
            .expect("the colour squares have a lock")
    }

    /// The colour a square is SHOWING, which is not the same question as
    /// what the settings hold: the control is written on every draw, and a
    /// square that went on showing a colour the theme is no longer built
    /// from is the lie the swatch row used to tell.
    fn a_square_shows(head: &WidgetRef, which: usize) -> u32 {
        let pick = head
            .child(live_id!(tb_body))
            .child(live_id!(tb_seed_row))
            .child(TB_COLOR_IDS[which])
            .child(live_id!(tb_color));
        let shown = pick.borrow::<FabColorPick>().expect("a colour control").rgba();
        packed_of(shown) | 0xFF
    }

    /// Whether a square is on the row at all, which is how the count says
    /// itself over the squares: the colours a lower count derives are not
    /// choices and have no square.
    fn a_square_is_shown(head: &WidgetRef, which: usize) -> bool {
        head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(TB_COLOR_IDS[which]).visible()
    }

    /// THE DIE ROLLS HOW MANY COLOURS. Over a spread of seeds it draws all
    /// four counts, evenly and not by accident, and the panel follows it:
    /// the squares a count derives leave the row and the ones it chooses
    /// show the colours the theme is built from.
    ///
    /// Seen failing before the ruling, where `randomize` kept the count on
    /// purpose and forty rolls in a row were four colours every time -- a
    /// Colours row offering four choices, three of which the die could
    /// never hand back.
    #[test]
    fn the_die_rolls_how_many_colours_and_the_panel_follows() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let mut seen: Vec<usize> = Vec::new();
        let mut at = 0.0;
        for seed in 0..40u64 {
            panel.tb_seed = seed;
            panel.tb_surprise();
            let params = panel.tb_builder.params();
            if seen.contains(&params.color_count) {
                continue;
            }
            seen.push(params.color_count);
            // That count on the screen: the squares it chooses, in the
            // colours the theme wears, and no square for the rest.
            at += 1.0;
            the_palette_lands(&mut cx, &mut panel, at);
            draw_the_theme_head(&mut cx, &mut panel, &head);
            let palette = panel.tb_builder.params().palette();
            for slot in SeedSlot::ALL {
                let which = slot.index();
                let chosen = slot.chosen_at(params.color_count);
                assert_eq!(
                    a_square_is_shown(&head, which),
                    chosen,
                    "at {} colour(s) the {} square is on the row when it should not be, or off it when it should",
                    params.color_count,
                    TB_COLOR_NAMES[which]
                );
                if chosen {
                    assert_eq!(
                        a_square_shows(&head, which),
                        palette[which] | 0xFF,
                        "the {} square shows a colour the theme is not built from",
                        TB_COLOR_NAMES[which]
                    );
                }
            }
        }
        seen.sort();
        assert_eq!(seen, COLOR_COUNTS.to_vec(), "forty rolls of the die never drew one of the four counts");
    }

    /// THE PALETTE'S LOCK HOLDS THE COUNT AND THE COLOURS THEMSELVES. The
    /// operator, correcting his own first wording: "the lock in front of the
    /// swatches doesn't only lock the amount, it also locks the colors
    /// themselves."
    ///
    /// So a die press with it on leaves how many colours there are and every
    /// one of the four exactly where they stand, byte for byte, on the
    /// settings and on the screen -- and rolls everything else, which is the
    /// half that says the lock is what held them.
    ///
    /// Seen failing with the count rolled and the colours left free, where
    /// a locked row kept its two squares and put two new colours on them.
    #[test]
    fn the_palette_lock_holds_the_count_and_the_four_colours() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        // A palette off the carousel, so the four squares hold four colours
        // somebody chose rather than the house's, and a count that is not
        // the one a roll opens on.
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        a_count_pressed(&mut cx, &mut panel, &head, 2, 1.0);
        panel.tb_locks[the_palette_lock()] = true;
        let start = panel.tb_builder.params();
        assert_eq!(start.color_count, 2, "the rung never set the count, so the roll has nothing to hold");

        let mut moved: Vec<f64> = Vec::new();
        let mut at = 2.0;
        for seed in 0..12u64 {
            panel.tb_seed = seed;
            panel.tb_surprise();
            let now = panel.tb_builder.params();
            assert_eq!(now.color_count, start.color_count, "the die moved how many colours there are, seed {seed}");
            assert_eq!(now.chosen_palette(), start.chosen_palette(), "the die moved one of the four colours, seed {seed}");
            // The squares that ARE shown are the chosen ones, so what the
            // person is looking at is held byte for byte; the slots a count
            // below four derives are a step of the primary on the page in
            // force and have no square at all.
            at += 1.0;
            the_palette_lands(&mut cx, &mut panel, at);
            draw_the_theme_head(&mut cx, &mut panel, &head);
            for slot in SeedSlot::ALL.iter().filter(|slot| slot.chosen_at(start.color_count)) {
                assert_eq!(
                    a_square_shows(&head, slot.index()),
                    start.chosen_palette()[slot.index()] | 0xFF,
                    "the {} square moved under a locked palette, seed {seed}",
                    TB_COLOR_NAMES[slot.index()]
                );
            }
            moved.push(now.roundness);
            moved.push(now.spacing);
            moved.push(now.font_size);
        }
        // And everything else rolled: a lock that quietly held the whole
        // section would pass every assertion above it.
        let stood = [start.roundness, start.spacing, start.font_size];
        assert!(
            moved.iter().any(|value| stood.iter().all(|was| (value - was).abs() > 1e-9)),
            "the die moved nothing at all with the palette locked: {moved:?}"
        );
    }

    /// A PALETTE OFF THE CAROUSEL LEAVES A LOCKED ROW OF SQUARES ALONE too,
    /// which is the first ruling's other half -- "when locked the slider
    /// won't move by clicking the dice or changing the palette" -- held to
    /// by the row the second ruling added.
    ///
    /// And the two Surface rows, which follow the Surf colour whenever it
    /// changes, are left where they stand: with the squares held that
    /// colour did not change, so there is nothing for them to follow. They
    /// are not locked and the die still rolls them; they simply have no
    /// reason to move here.
    ///
    /// The carousel is grown from the seed slot's colour, which was held
    /// too, so it comes back the same row and the chip that was chosen
    /// keeps its outline.
    #[test]
    fn a_locked_palette_is_left_alone_by_a_chip_and_keeps_its_outline() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        // Both Surface rows dragged well away, so a chip that moved them
        // would be caught.
        panel.tb_gesture_ended(BuildRow::Saturation, 30.0);
        panel.tb_gesture_ended(BuildRow::Lightness, 21.0);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        panel.tb_locks[the_palette_lock()] = true;
        let start = panel.tb_builder.params();

        a_press_on_chip(&mut cx, &mut panel, &head, 3);
        let now = panel.tb_builder.params();
        assert_eq!(now.color_count, start.color_count, "a palette moved how many colours there are");
        assert_eq!(now.chosen_palette(), start.chosen_palette(), "a palette moved the four colours under a lock");
        assert_eq!(now.saturation, start.saturation, "the Saturation row followed a Surf colour that never changed");
        assert_eq!(now.lightness, start.lightness, "the Lightness row followed a Surf colour that never changed");

        // The die, with the same lock on, still moves those two rows: they
        // were not locked, they were only left with nothing to follow.
        panel.tb_seed = 7;
        panel.tb_surprise();
        let rolled = panel.tb_builder.params();
        assert_ne!(rolled.lightness, start.lightness, "the palette's lock held the Lightness row as well");

        // And the chip that was chosen is still the one marked, on a row
        // grown again from the colour that was held.
        panel.tb_builder.set(start);
        panel.tb_suggest_again();
        let chosen = panel.tb_chosen_index().expect("the palette in force is marked by no chip");
        panel.tb_seed = 9;
        panel.tb_surprise();
        the_palette_lands(&mut cx, &mut panel, 6.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(
            panel.tb_chosen_index(),
            Some(chosen),
            "a roll with the colours held grew another row of chips, or lost the one that was chosen"
        );
        assert_eq!(carousel_chosen(&head), Some(chosen), "the chip on the screen lost its outline");
    }

    /// THE PALETTE'S LOCK DOES NOT DISTURB THE NINE, in either direction: a
    /// roll with only it on still moves the sliders, and a roll with a
    /// slider locked still rolls the colours and the count.
    #[test]
    fn the_palette_lock_and_the_slider_locks_keep_out_of_each_other() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        panel.tb_gesture_ended(BuildRow::Roundness, 7.0);
        panel.tb_gesture_ended(BuildRow::Spacing, 9.0);
        let start = panel.tb_builder.params();

        // Only the palette held: the sliders still roll.
        panel.tb_locks = [false; BuildLock::ALL.len()];
        panel.tb_locks[the_palette_lock()] = true;
        panel.tb_seed = 3;
        panel.tb_surprise();
        let rolled = panel.tb_builder.params();
        assert_eq!(rolled.chosen_palette(), start.chosen_palette(), "the palette's lock let the colours go");
        assert!(
            rolled.roundness != start.roundness || rolled.spacing != start.spacing,
            "the palette's lock held the sliders as well"
        );

        // Only a slider held: the colours and the count still roll.
        panel.tb_builder.set(start);
        panel.tb_locks = [false; BuildLock::ALL.len()];
        let at = BuildLock::ALL
            .iter()
            .position(|one| *one == BuildLock::Row(BuildRow::Roundness))
            .expect("the roundness has a lock");
        panel.tb_locks[at] = true;
        let mut counts: Vec<usize> = Vec::new();
        for seed in 0..12u64 {
            panel.tb_builder.set(start);
            panel.tb_seed = seed;
            panel.tb_surprise();
            let rolled = panel.tb_builder.params();
            assert_eq!(rolled.roundness, start.roundness, "the roundness moved with its own lock on, seed {seed}");
            assert_ne!(rolled.chosen_palette(), start.chosen_palette(), "a slider's lock held the colours, seed {seed}");
            if !counts.contains(&rolled.color_count) {
                counts.push(rolled.color_count);
            }
        }
        assert!(counts.len() > 1, "a slider's lock held the count: every roll came back {counts:?}");
        let _ = head;
    }

    /// A LOCK NEVER STOPS THE PERSON, the tenth one either: with the colour
    /// squares held, a press on a rung still sets the count, an edit in a
    /// square's popover still lands, and a colour carried onto another
    /// square still trades places with it.
    ///
    /// What the lock is about is what happens to the row WITHOUT a hand on
    /// it, and a person who locks their palette and then edits it has
    /// plainly changed their mind about one colour, not about the lock.
    #[test]
    fn a_locked_palette_still_answers_the_hand() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        panel.tb_locks[the_palette_lock()] = true;

        // The rungs.
        a_count_pressed(&mut cx, &mut panel, &head, 3, 1.0);
        assert_eq!(panel.tb_builder.params().color_count, 3, "a locked row refused a press on a rung");
        a_count_pressed(&mut cx, &mut panel, &head, 4, 2.0);
        assert_eq!(panel.tb_builder.params().color_count, 4, "a locked row refused a second rung");

        // A colour edited in its popover, which is the route the control
        // reports on when a hand lets go of the wheel.
        let edited = 0x3A_6E_C8_FF;
        panel.tb_color_ended(1, edited);
        assert_eq!(panel.tb_builder.params().chosen_palette()[1], edited, "a locked row refused an edit");
        the_palette_lands(&mut cx, &mut panel, 3.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(a_square_shows(&head, 1), edited, "the edited square is not showing the colour it was given");

        // And a colour carried onto another square.
        let was = panel.tb_builder.params().palette();
        let mut hand = Carry::down(&mut cx, &mut panel, &head, 0);
        let over_the_tertiary = a_square_middle(&cx, &head, 2);
        hand.move_to(&mut cx, &mut panel, &head, dvec2(hand.at.x + 10.0, hand.at.y));
        hand.move_to(&mut cx, &mut panel, &head, over_the_tertiary);
        hand.up(&mut cx, &mut panel, &head);
        assert_eq!(
            panel.tb_builder.params().palette(),
            [was[2], was[1], was[0], was[3]],
            "a locked row refused a colour carried onto another square"
        );
    }

    /// The locks are the person's and live as long as the panel does: the
    /// section folded and opened again finds the same rows locked, and a
    /// fresh panel opens with none of them locked. A press on the lock is
    /// what sets it, and the face that is drawn turns over with it.
    #[test]
    fn the_locks_survive_the_fold_and_a_fresh_panel_opens_unlocked() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        assert_eq!(panel.tb_locks, [false; BuildLock::ALL.len()], "a fresh panel opens with a row locked");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let which = BuildLock::Row(BuildRow::Lightness);
        let at = BuildLock::ALL.iter().position(|one| *one == which).expect("the lightness has a lock");
        assert!(the_lock_face(&head, which, false).visible(), "the open padlock is not the one drawn");
        assert!(!the_lock_face(&head, which, true).visible(), "both padlocks are drawn at once");

        let face = the_lock_face(&head, which, false);
        one_press_on(&mut cx, &mut panel, &head, &face);
        assert!(panel.tb_locks[at], "the press never reached the lock");
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(the_lock_face(&head, which, true).visible(), "the shut padlock is not the one drawn");
        assert!(!the_lock_face(&head, which, false).visible(), "the open padlock is still drawn");

        // Folded and opened again: the routes went and came back, the lock
        // stayed where the person set it.
        panel.toggle_theme_builder(&mut cx);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_lock_uids, [[0; 2]; BuildLock::ALL.len()], "a lock is still routed with the section folded");
        assert!(panel.tb_locks[at], "folding the section took the lock off");
        panel.toggle_theme_builder(&mut cx);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(panel.tb_locks[at], "opening the section again took the lock off");
        assert!(the_lock_face(&head, which, true).visible(), "the row came back without its lock drawn");
        assert_ne!(panel.tb_lock_uids[at][1], 0, "the lock came back unrouted");

        // And the next press lets the row go again.
        let face = the_lock_face(&head, which, true);
        one_press_on(&mut cx, &mut panel, &head, &face);
        assert!(!panel.tb_locks[at], "the second press did not let the row go");

        // The tenth lock is the same lock in front of a row that is not a
        // settings row at all, so it is walked the same way: pressed, its
        // shut face drawn, carried through a fold, and let go again.
        let palette = the_palette_lock();
        let face = the_lock_face(&head, BuildLock::Palette, false);
        one_press_on(&mut cx, &mut panel, &head, &face);
        assert!(panel.tb_locks[palette], "the press never reached the palette's lock");
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(the_lock_face(&head, BuildLock::Palette, true).visible(), "the palette's shut padlock is not drawn");
        assert!(!the_lock_face(&head, BuildLock::Palette, false).visible(), "both of the palette's padlocks are drawn");
        panel.toggle_theme_builder(&mut cx);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        panel.toggle_theme_builder(&mut cx);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(panel.tb_locks[palette], "the fold took the palette's lock off");
        assert_ne!(panel.tb_lock_uids[palette][1], 0, "the palette's lock came back unrouted");
        let face = the_lock_face(&head, BuildLock::Palette, true);
        one_press_on(&mut cx, &mut panel, &head, &face);
        assert!(!panel.tb_locks[palette], "the second press did not let the palette go");
    }

    /// A lock says what it does under the pointer, in the row's own name,
    /// and says a different thing shut from open. Only the face that is
    /// DRAWN answers: the other one keeps a rectangle from the last time it
    /// was up, and a tip off a control nobody can see is a tip about
    /// nothing.
    #[test]
    fn a_lock_says_what_it_does_under_the_pointer() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let which = BuildLock::Row(BuildRow::Spacing);
        let at = BuildLock::ALL.iter().position(|one| *one == which).expect("the spacing has a lock");
        fn middle(cx: &Cx, head: &WidgetRef, which: BuildLock, locked: bool) -> Vec2d {
            let face = the_lock_face(head, which, locked).area().rect(cx);
            face.pos + face.size * 0.5
        }

        let open = middle(&cx, &head, which, false);
        let (rect, text) = panel.tb_lock_tip(&cx, &sidebar, open).expect("the open lock says nothing");
        assert!(rect.size.x > 0.0);
        assert!(text.contains("Spacing"), "the tip does not name the row: {text}");
        assert!(text.starts_with("hold "), "the open lock's tip does not offer to hold the row: {text}");
        // Nowhere near a lock, nothing.
        assert!(panel.tb_lock_tip(&cx, &sidebar, dvec2(open.x - 200.0, open.y)).is_none());

        panel.tb_locks[at] = true;
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let shut = middle(&cx, &head, which, true);
        let (_, text) = panel.tb_lock_tip(&cx, &sidebar, shut).expect("the shut lock says nothing");
        assert!(text.contains("Spacing"), "the tip does not name the row: {text}");
        assert!(text.contains("held where it is"), "the shut lock's tip does not say the row is held: {text}");
        // And the face that is not drawn answers nothing, though it still
        // has the rectangle it had.
        assert!(
            panel.tb_lock_tip(&cx, &sidebar, open).is_none_or(|(_, said)| said.contains("held where it is")),
            "the padlock that is not drawn answered for the row"
        );

        // The palette's says the second thing as well, because that row
        // holds two: how many colours there are and which they are. The
        // operator had to say the second one twice, so the tip says it.
        let at = middle(&cx, &head, BuildLock::Palette, false);
        let (_, text) = panel.tb_lock_tip(&cx, &sidebar, at).expect("the palette's lock says nothing");
        assert!(text.contains(TB_PALETTE_LABEL), "the palette's tip does not name its row: {text}");
        assert!(text.contains("how many colours"), "the palette's tip does not say it holds the count: {text}");
        assert!(text.contains("the four themselves"), "the palette's tip does not say it holds the colours: {text}");
        panel.tb_locks[the_palette_lock()] = true;
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let shut = middle(&cx, &head, BuildLock::Palette, true);
        let (_, said) = panel.tb_lock_tip(&cx, &sidebar, shut).expect("the palette's shut lock says nothing");
        assert_ne!(said, text, "the palette's lock says the same thing shut as open");
        assert!(said.contains("held where it is"), "the palette's shut lock does not say the row is held: {said}");
    }

    /// EVERY ROW CARRIES A LOCK, at its left and in front of its name, and
    /// the ten of them stand in one column -- the nine settings rows and
    /// the row of colour squares above them. Each is a square with its
    /// padlock dead centre and no word on it -- the trap the die is held
    /// to, and held to here for the same reason: an empty label still takes
    /// the spacing after an icon. All of it inside the default sidebar,
    /// which is what the operator asked to be checked, and for the palette
    /// at every one of the four counts, since each count is a different
    /// number of squares sharing what the lock leaves.
    #[test]
    fn every_settings_row_carries_a_centred_lock_that_fits_the_sidebar() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        // A text colour chosen, so the tint row answers and is drawn like
        // the rest rather than dimmed.
        panel.tb_text_color_chosen(Some(SeedSlot::Tertiary));
        the_builder_settles(&mut cx, &mut panel);
        let width = DEFAULT_SIDEBAR_WIDTH - 8.0;
        draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
        draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
        let head_rect = head.area().rect(&cx);
        let right = head_rect.pos.x + head_rect.size.x - 4.0 + 0.5;
        let rows = head.child(live_id!(tb_body)).child(live_id!(tb_rows));
        let mut lefts: Vec<f64> = Vec::new();
        for which in BuildLock::ALL {
            let button = the_lock_face(&head, which, false);
            let face = button.area().rect(&cx);
            assert!(face.size.x > 0.0 && face.size.y > 0.0, "{}'s lock drew nothing", which.label());
            assert!(
                (face.size.x - face.size.y).abs() < 0.5,
                "{}'s lock is {} by {}",
                which.label(),
                face.size.x,
                face.size.y
            );
            assert_eq!(button.text(), "", "{}'s lock carries a word", which.label());
            let icon = button.borrow::<crate::Button>().expect("the lock is a button").draw_icon.area().rect(&cx);
            assert!(icon.size.x > 0.0 && icon.size.y > 0.0, "{}'s padlock drew nothing", which.label());
            let (icon_mid, face_mid) = (icon.pos + icon.size * 0.5, face.pos + face.size * 0.5);
            assert!(
                (icon_mid.x - face_mid.x).abs() <= 0.5 && (icon_mid.y - face_mid.y).abs() <= 0.5,
                "{}'s padlock sits at {icon_mid:?}, off its button's centre {face_mid:?}",
                which.label()
            );
            assert!((icon.size.x - 10.0).abs() < 0.5, "{}'s padlock is {} points wide, not 10", which.label(), icon.size.x);
            // In front of the row's own control, and the whole row still
            // inside the sidebar.
            let line = which.line_in(&head.child(live_id!(tb_body))).area().rect(&cx);
            assert!(face.pos.x >= line.pos.x - 0.5, "{}'s lock stands outside its row", which.label());
            assert!(
                line.pos.x + line.size.x <= right,
                "{} runs past the head's padding at the default sidebar",
                which.label()
            );
            let after = match which {
                BuildLock::Row(one) => the_row(&head, one).area().rect(&cx),
                BuildLock::TextColor => rows
                    .child(live_id!(tb_text_color_row))
                    .child(live_id!(tb_text_color_name))
                    .area()
                    .rect(&cx),
                // The first square of the palette, which is the primary's
                // and is shown at every count.
                BuildLock::Palette => head
                    .child(live_id!(tb_body))
                    .child(live_id!(tb_seed_row))
                    .child(TB_COLOR_IDS[0])
                    .child(live_id!(tb_color))
                    .area()
                    .rect(&cx),
            };
            assert!(after.size.x > 0.0, "{}'s control drew nothing", which.label());
            assert!(
                face.pos.x + face.size.x <= after.pos.x + 0.5,
                "{}'s lock is not in front of the row",
                which.label()
            );
            lefts.push(face.pos.x);
        }
        let widest = lefts.iter().fold(0.0f64, |most, at| most.max(*at));
        let narrowest = lefts.iter().fold(f64::INFINITY, |least, at| least.min(*at));
        assert!(widest - narrowest <= 0.5, "the ten locks do not stand in one column: {lefts:?}");
        // The picker's name still lines up with the sliders' names behind
        // the locks, which is what makes the Text group one column.
        let name = rows
            .child(live_id!(tb_text_color_row))
            .child(live_id!(tb_text_color_name))
            .area()
            .rect(&cx);
        // The picker's word stands inside the same name column the sliders
        // write theirs in: a slider draws its name from the column's left
        // edge and a label centres its word in the column, so the two are
        // the same column rather than the same point.
        let label = the_row(&head, BuildRow::TextContrast)
            .as_fab_slider()
            .borrow()
            .expect("a slider row")
            .label_rect(&cx);
        assert!(
            name.pos.x >= label.pos.x - 0.5 && name.pos.x + name.size.x <= label.pos.x + 92.0 + 0.5,
            "the picker's name runs {}..{} and the sliders' column starts at {}",
            name.pos.x,
            name.pos.x + name.size.x,
            label.pos.x
        );
        // And the palette's own row fits at every count, lock and all. Four
        // squares is the tightest of them -- fewer squares is fewer columns
        // over the same width -- and the lock takes its room off the front
        // of all four.
        for count in COLOR_COUNTS {
            panel.tb_count_chosen(count);
            the_builder_settles(&mut cx, &mut panel);
            draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
            draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
            let seed_row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
            let line = seed_row.area().rect(&cx);
            assert!(
                line.pos.x + line.size.x <= right,
                "the colour squares run past the head's padding at {count} colour(s)"
            );
            let lock = the_lock_face(&head, BuildLock::Palette, false).area().rect(&cx);
            assert!(lock.size.x > 0.0, "the palette's lock drew nothing at {count} colour(s)");
            for slot in SeedSlot::ALL.iter().filter(|slot| slot.chosen_at(count)) {
                let square = seed_row.child(TB_COLOR_IDS[slot.index()]).child(live_id!(tb_color)).area().rect(&cx);
                assert!(square.size.x > 0.0, "a square drew nothing at {count} colour(s)");
                assert!(
                    square.pos.x >= lock.pos.x + lock.size.x - 0.5,
                    "a square stands in front of the lock at {count} colour(s)"
                );
            }
        }
    }

    /// The outline stays on the chip that was chosen across a redraw, and
    /// every control that moves the palette out from under the strip takes
    /// it off.
    #[test]
    fn the_chosen_palette_outlives_a_redraw_and_is_let_go_by_the_controls() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        a_press_on_chip(&mut cx, &mut panel, &head, 3);
        assert_eq!(panel.tb_chosen_index(), Some(3));

        // A redraw is the test, not a formality: the mark is written into
        // the chip on every draw off state that has to survive the wipe.
        the_palette_lands(&mut cx, &mut panel, 0.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_chosen_index(), Some(3), "the redraw lost the chosen palette");
        assert_eq!(
            carousel_chosen(&head),
            Some(3),
            "the chosen chip is not the one wearing the outline, or a chip nobody pressed is"
        );

        // A colour edited by hand, through the route its control takes: the
        // palette is the person's own from then on. The other three stay as
        // they were on the screen, the outline comes off the chip it started
        // from -- and the strip is grown again from THAT square, because the
        // colour last touched is the one the chips follow.
        let offers = panel.tb_suggestions.clone();
        let was = panel.tb_builder.params().palette();
        let edited = 0x3A_6E_C8_FF;
        let uid = panel.tb_color_uids[1];
        assert_ne!(uid, 0, "the secondary's control was never routed");
        let actions = cx.capture_actions(|cx| {
            let rgba = rgba_of(edited);
            cx.widget_action(WidgetUid(uid), FabColorPickAction::Ended(vec4(rgba[0], rgba[1], rgba[2], rgba[3])));
        });
        panel.handle_sidebar_actions(&mut cx, &actions);
        let now = panel.tb_builder.params().palette();
        assert_eq!(now, [was[0], edited, was[2], was[3]], "editing the secondary moved some other colour");
        assert_eq!(panel.tb_chosen_index(), None, "an edited palette left the chip it started from outlined");
        assert!(panel.tb_apply_at_once, "an edited colour is waiting for a settle nobody is dragging");
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), None, "an edited palette left a chip outlined");
        assert_ne!(panel.tb_suggestions, offers, "editing the secondary left the strip grown from the primary");
        assert_eq!(panel.tb_seed_slot, SeedSlot::Secondary, "the edit did not make that square the seed");
        assert!(
            panel.tb_suggestions.iter().all(|offer| offer.colors[1] == edited),
            "a chip does not hold the colour just edited"
        );
        assert_eq!(panel.tb_chosen_index(), None, "the settle put the outline back on an edited palette");

        // The surprise, over a palette chosen again. It lets the chip go at
        // once, and on the settle the palette it drew is marked by the chip
        // that IS it -- the plain one of its harmony -- so the row outlines
        // it rather than showing none in force.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        a_press_on_chip(&mut cx, &mut panel, &head, 1);
        assert_eq!(panel.tb_chosen_index(), Some(1));
        panel.tb_surprise();
        assert_eq!(panel.tb_chosen_index(), None, "the surprise left a chip outlined");
        let drawn = panel.tb_builder.params().palette();
        let harmony = panel.tb_builder.params().harmony;
        the_palette_lands(&mut cx, &mut panel, 2.0);
        let at = panel.tb_chosen_index().expect("the surprise's palette is marked by no chip");
        let offer = &panel.tb_suggestions[at];
        assert_eq!((offer.harmony, offer.mood), (Some(harmony), None), "some other chip took the surprise's name");
        assert_eq!(panel.tb_builder.params().palette(), drawn, "marking the surprise moved its colours");
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), Some(at), "the surprise's palette is not the chip outlined");

        // And a new primary, which grows a whole new row of palettes: the
        // one that was chosen is not among them, so nothing is marked and the
        // four on the controls are the person's own.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        a_press_on_chip(&mut cx, &mut panel, &head, 0);
        assert_eq!(panel.tb_chosen_index(), Some(0));
        let chosen = panel.tb_chosen.clone().expect("a palette was chosen");
        panel.tb_color_ended(0, 0x18_C0_4A_FF);
        the_palette_lands(&mut cx, &mut panel, 3.0);
        assert_eq!(panel.tb_chosen_index(), None, "a new primary left the old palette outlined");
        assert!(panel.tb_chosen.is_none(), "the old palette is still remembered as the chosen one");
        assert_eq!(panel.tb_builder.params().favourite, 0x18_C0_4A_FF, "the strip is not grown from the new primary");
        assert!(
            !panel.tb_suggestions.contains(&chosen),
            "a new primary grew the same palettes, so nothing about dropping it was tested"
        );
    }

    /// The lightness slider does not touch the row of chips, wherever it is
    /// carried and however it is carried there.
    ///
    /// A chip is the palette's own four colours now -- the surface square
    /// included -- so the offers on the other side of the middle are the
    /// offers on this side, byte for byte, and the palette in force keeps its
    /// outline all the way across. Nothing is regrown, nothing is reshuffled,
    /// and the chip that is marked and the theme that is worn go on saying
    /// the same thing.
    ///
    /// Seen failing on the build before it, where the strip was grown again
    /// for the other appearance and the chip that had been chosen was no
    /// longer in the list: the row had to hunt for an equivalent, and the
    /// outline jumped from one chip to another under the hand.
    #[test]
    fn the_lightness_leaves_the_row_of_chips_alone() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        let head = the_builder_drawn(&mut cx, &mut panel);

        // One the rule grew, which is its harmony and its mood. The rule's
        // chips stand behind the curated ones now, so the row is asked where
        // its first mood is rather than counted along to it.
        let first_mood = panel
            .tb_suggestions
            .iter()
            .position(|offer| offer.harmony.is_some() && offer.mood.is_some())
            .expect("the rule grew no palette in a mood");
        a_press_on_chip(&mut cx, &mut panel, &head, first_mood);
        the_palette_lands(&mut cx, &mut panel, 0.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let was = panel.tb_chosen.clone().expect("a palette was chosen");
        assert!(was.harmony.is_some() && was.mood.is_some(), "the chip pressed was not one the rule grew");
        let row_was = panel.tb_suggestions.clone();

        across_the_middle(&mut panel);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_suggestions, row_was, "the other page grew a different row of chips");
        let at = panel.tb_chosen_index().expect("the other page left no chip marked at all");
        let now = panel.tb_suggestions[at].clone();
        assert_eq!(now, was, "some other palette took the outline");
        assert_eq!(
            panel.tb_builder.params().seeds,
            Some(now.seeds),
            "the chip that is marked and the theme that is worn are two different palettes"
        );
        assert_eq!(carousel_chosen(&head), Some(at), "the marked palette is not the one wearing the outline");
        assert!(
            a_chip_shown_whole(&mut cx, &head, at),
            "the marked palette is outside the carousel's window"
        );

        // And one out of the book, which is its name.
        panel.tb_color_ended(0, crate::theme_combinations::COMBINATIONS[0][0]);
        the_palette_lands(&mut cx, &mut panel, 2.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let at = panel
            .tb_suggestions
            .iter()
            .position(|offer| offer.label.starts_with(COMBINATION_LABEL))
            .expect("a colour out of the book found no combination");
        let named = panel.tb_suggestions[at].label.clone();
        a_press_on_chip(&mut cx, &mut panel, &head, at);
        the_palette_lands(&mut cx, &mut panel, 3.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_chosen_index(), Some(at));

        across_the_middle(&mut panel);
        the_palette_lands(&mut cx, &mut panel, 4.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let at = panel.tb_chosen_index().expect("the other page left the combination unmarked");
        let now = panel.tb_suggestions[at].clone();
        assert_eq!(now.label, named, "some other palette took the outline");
        assert_eq!(panel.tb_builder.params().seeds, Some(now.seeds));
        assert_eq!(carousel_chosen(&head), Some(at), "the combination in force is not the chip outlined");

        // And a drag that crosses, rather than a release: nothing is owed,
        // because there is nothing over there that is not over here.
        let dark = panel.tb_builder.params().dark();
        let row_was = panel.tb_suggestions.clone();
        panel.tb_row_moved(BuildRow::Lightness, BuilderParams::house(!dark).lightness * 100.0);
        assert!(!panel.tb_suggest_due, "the lightness crossing its middle asked for the strip again");
        the_palette_lands(&mut cx, &mut panel, 5.0);
        assert_eq!(panel.tb_suggestions, row_was, "the drag across grew a different row of chips");
        let at = panel.tb_chosen_index().expect("the drag across left the combination unmarked");
        assert_eq!(panel.tb_suggestions[at].label, named);
        // And inside one half, as it always did.
        panel.tb_row_moved(BuildRow::Lightness, BuilderParams::house(dark).lightness * 100.0 + if dark { -5.0 } else { 5.0 });
        assert_eq!(panel.tb_builder.params().dark(), dark);
        panel.tb_suggest_due = false;
        panel.tb_row_moved(BuildRow::Saturation, 10.0);
        panel.tb_row_moved(BuildRow::Lightness, BuilderParams::house(dark).lightness * 100.0);
        assert!(!panel.tb_suggest_due, "a background row inside one half asked for the strip again");
        assert_eq!(panel.tb_suggestions, row_was, "a background row grew a different row of chips");
    }

    /// A palette the regrown row has no equivalent for is let go outright:
    /// the outline comes off AND the named companions go with it, so the
    /// chip and the theme cannot be left disagreeing the other way round.
    ///
    /// The switch is what regrows the row here. The lightness crossing its
    /// middle used to, and does not any more -- a chip is the palette, and
    /// the palettes are the same on both sides of the middle -- but the
    /// "Adjust" switch remakes every chip that came off a list, so a palette
    /// chosen before the flip can genuinely be one the row no longer holds.
    #[test]
    fn a_palette_the_row_no_longer_offers_is_let_go_whole() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        let head = the_builder_drawn(&mut cx, &mut panel);
        a_press_on_chip(&mut cx, &mut panel, &head, 1);
        the_palette_lands(&mut cx, &mut panel, 0.0);
        assert!(panel.tb_chosen_index().is_some());

        // A palette that stands for nothing in any list: the equivalent is
        // looked for by what a palette IS, so a made-up harmony and mood
        // pair is one the other page cannot answer.
        let mut orphan = panel.tb_chosen.clone().expect("a palette was chosen");
        orphan.label = "Nowhere, nohow".to_string();
        orphan.harmony = None;
        orphan.mood = None;
        panel.tb_chosen = Some(orphan);

        let flip = !panel.tb_adjust;
        panel.tb_adjust_chosen(flip);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(
            panel.tb_chosen.as_ref().is_none_or(|chosen| chosen.label != "Nowhere, nohow"),
            "a palette nothing offers is still remembered as the chosen one"
        );
        // What is left on the controls is the plain palette of the harmony
        // the chip was grown in, and the chip that IS that palette is the one
        // marked: the chip and the theme agree either way round.
        match panel.tb_chosen_index() {
            Some(at) => assert_eq!(
                panel.tb_builder.params().seeds,
                Some(panel.tb_suggestions[at].seeds),
                "the chip marked and the palette worn are two different palettes"
            ),
            None => assert_eq!(
                panel.tb_builder.params().seeds,
                None,
                "the outline came off a palette whose companions are still on the controls"
            ),
        }
    }

    /// A press that travels along the carousel moves it with the hand and
    /// chooses nothing; one that stays put is a press on the chip under it,
    /// wherever along the row that chip is.
    #[test]
    fn a_drag_along_the_carousel_scrolls_it_and_picks_nothing() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let row = the_carousel(&head).area().rect(&mut cx);
        assert_eq!(carousel_scroll(&head), 0.0, "the carousel opened somewhere along its row");
        let was = panel.tb_builder.rebuilds();

        // Leftwards by a hundred points: the row follows the hand, so what
        // stood a hundred points right of the press is under it now.
        let from = dvec2(row.pos.x + 120.0, row.pos.y + 40.0);
        let actions = a_drag_on(&mut cx, &mut panel, &head, from, from - dvec2(100.0, 0.0));
        assert!(
            (carousel_scroll(&head) - 100.0).abs() < 0.5,
            "a drag of 100 points moved the row {}",
            carousel_scroll(&head)
        );
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action.as_widget_action().map(|a| a.cast::<FabPaletteCarouselAction>()), Some(FabPaletteCarouselAction::Pick(_)))),
            "a drag along the row picked the chip it ended on"
        );
        assert_eq!(panel.tb_chosen, None, "a drag along the row chose a palette");
        assert!(!panel.tb_apply_at_once, "a drag along the row asked for an install");
        assert_eq!(panel.tb_builder.rebuilds(), was);

        // Dragged past either end, it stops at the end. The drag is measured
        // off the row rather than named, since how long the row is depends on
        // how many palettes the colour found.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let end = the_carousel(&head).borrow::<FabPaletteCarousel>().expect("a carousel").max_scroll(&cx);
        assert!(end > 0.0);
        a_drag_on(&mut cx, &mut panel, &head, from, from - dvec2(end + 1000.0, 0.0));
        assert_eq!(carousel_scroll(&head), end, "a drag ran the row past its last chip");
        a_drag_on(&mut cx, &mut panel, &head, from, from + dvec2(end + 1000.0, 0.0));
        assert_eq!(carousel_scroll(&head), 0.0, "a drag ran the row back past its first chip");

        // A hand that wobbles a point or two is still pressing, and a chip
        // far along the row is chosen and worn like the first one.
        let far = panel.tb_suggestions.len() - 3;
        let rect = a_chip_in_view(&mut cx, &mut panel, &head, far);
        let at = rect.pos + rect.size * 0.5;
        a_drag_on(&mut cx, &mut panel, &head, at, at + dvec2(2.0, 1.0));
        assert_eq!(panel.tb_chosen_index(), Some(far), "a press that wobbled did not choose the chip under it");
        assert!(panel.tb_apply_at_once, "the palette chosen far along the row is not going on at once");
        panel.tb_settle(&mut cx, 0.5);
        assert_eq!(panel.tb_builder.rebuilds(), was + 1, "the palette chosen far along the row never went on the app");
        panel.tb_settle(&mut cx, 1.0);
        assert_eq!(panel.tb_builder.rebuilds(), was + 1, "the palette went in twice");
    }

    /// The wheel and a sideways delta both move the carousel, and both stop
    /// at its ends; the arrow keys step it a chip at a time once it has the
    /// keyboard.
    #[test]
    fn the_wheel_and_a_sideways_delta_scroll_the_carousel_and_stop_at_its_ends() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let row = the_carousel(&head).area().rect(&mut cx);
        let over = row.pos + row.size * 0.5;
        let end = the_carousel(&head).borrow::<FabPaletteCarousel>().expect("a carousel").max_scroll(&cx);
        assert!(end > 100.0, "the row barely scrolls, so its ends are untested");

        // A plain wheel: there is nothing vertical over a row one chip high.
        a_scroll_over(&mut cx, &mut panel, &head, over, 0.0, 40.0);
        assert_eq!(carousel_scroll(&head), 40.0, "a plain wheel did not move the row");
        // A sideways delta, back the other way.
        a_scroll_over(&mut cx, &mut panel, &head, over, -15.0, 0.0);
        assert_eq!(carousel_scroll(&head), 25.0, "a sideways delta did not move the row");
        // Both ends hold.
        a_scroll_over(&mut cx, &mut panel, &head, over, 0.0, 1.0e5);
        assert_eq!(carousel_scroll(&head), end, "the wheel ran the row past its last chip");
        a_scroll_over(&mut cx, &mut panel, &head, over, 1.0e5, 0.0);
        assert_eq!(carousel_scroll(&head), end);
        a_scroll_over(&mut cx, &mut panel, &head, over, -1.0e5, 0.0);
        assert_eq!(carousel_scroll(&head), 0.0, "a sideways delta ran the row back past its first chip");
        // And a wheel anywhere else is not the row's.
        a_scroll_over(&mut cx, &mut panel, &head, row.pos - dvec2(0.0, 30.0), 0.0, 40.0);
        assert_eq!(carousel_scroll(&head), 0.0, "a wheel off the row moved it");
        assert_eq!(panel.tb_chosen, None, "scrolling the row chose a palette");

        // The keyboard, once a press has given it to the row: the gap
        // between two chips is aimed at no palette, so the press there
        // takes the keyboard and chooses nothing.
        a_drag_on(&mut cx, &mut panel, &head, row.pos + dvec2(23.5, 40.0), row.pos + dvec2(23.5, 40.0));
        assert_eq!(panel.tb_chosen, None, "a press in the gap between two chips chose one");
        assert!(
            cx.has_key_focus(the_carousel(&head).area()),
            "the press left the keyboard elsewhere, so the arrows below reach nothing"
        );
        let key = |key_code| {
            Event::KeyDown(KeyEvent {
                key_code,
                is_repeat: false,
                modifiers: KeyModifiers::default(),
                time: 3.0,
            })
        };
        head.handle_event(&mut cx, &key(KeyCode::ArrowRight), &mut Scope::empty());
        assert_eq!(carousel_scroll(&head), 25.0, "the right arrow did not step the row one chip");
        head.handle_event(&mut cx, &key(KeyCode::End), &mut Scope::empty());
        assert_eq!(carousel_scroll(&head), end);
        head.handle_event(&mut cx, &key(KeyCode::ArrowRight), &mut Scope::empty());
        assert_eq!(carousel_scroll(&head), end, "the arrow ran the row past its last chip");
        head.handle_event(&mut cx, &key(KeyCode::ArrowLeft), &mut Scope::empty());
        assert_eq!(carousel_scroll(&head), end - 25.0);
        head.handle_event(&mut cx, &key(KeyCode::Home), &mut Scope::empty());
        assert_eq!(carousel_scroll(&head), 0.0);
    }

    /// The chip in force is brought into the carousel's window when it is
    /// changed from outside -- here the "Adjust" switch, which remakes every
    /// chip that came off a list and marks the same combination in its new
    /// form -- because the outline is the only thing that says which palette
    /// is in force, and an outline nobody can see says nothing.
    #[test]
    fn the_chip_in_force_is_brought_into_view_when_it_changes_from_outside() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        let head = the_builder_drawn(&mut cx, &mut panel);
        // A favourite the page can be told from on EITHER side of the
        // lightness axis, so that carrying the lightness across its middle is
        // genuinely a second theme. A brighter colour than this can only have
        // a dark page and a darker one only a light page -- the page goes
        // where the colour leaves it room -- and such a palette builds the
        // same theme in both halves of the slider, with nothing for the carry
        // below to install.
        panel.tb_color_ended(0, 0x20_60_E0_FF);
        the_palette_lands(&mut cx, &mut panel, 0.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        // One off the book, the last of them, far enough along that it is off
        // the screen at the start of the row -- and one the switch really
        // does remake.
        let far = panel
            .tb_suggestions
            .iter()
            .rposition(|offer| offer.label.starts_with(COMBINATION_LABEL))
            .expect("the colour found no combination at all");
        let was = panel.tb_suggestions[far].clone();
        a_press_on_chip(&mut cx, &mut panel, &head, far);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_chosen_index(), Some(far));
        // The row scrolled back to its start by hand, the chip out of sight.
        the_carousel(&head).borrow_mut::<FabPaletteCarousel>().expect("a carousel").set_scroll(&mut cx, 0.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(!a_chip_shown_whole(&mut cx, &head, far), "the chip is on the screen at the row's start, so nothing is tested");
        // Nothing moved from outside, so nothing moves the row: a redraw is
        // not a change, and a row that jumped back to the chip in force on
        // every draw could never be scrolled away from it.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_scroll(&head), 0.0, "a redraw brought the chip in force back into view");

        let flip = !panel.tb_adjust;
        panel.tb_adjust_chosen(flip);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let at = panel.tb_chosen_index().expect("the switch left no chip marked");
        assert_ne!(panel.tb_suggestions[at].colors, was.colors, "the switch remade nothing, so nothing is tested");
        assert_eq!(carousel_chosen(&head), Some(at), "the carousel outlines some other chip than the one in force");
        assert!(
            a_chip_shown_whole(&mut cx, &head, at),
            "the chip in force changed from outside and was left off the screen"
        );
    }

    /// A new favourite grows a new row, and the carousel goes back to its
    /// start for it. The same favourite grown for the other page is the same
    /// row in other colours, and it stays where it was.
    #[test]
    fn a_new_favourite_puts_the_carousel_back_at_its_start() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let row = the_carousel(&head).area().rect(&mut cx);
        let over = row.pos + row.size * 0.5;

        // The same favourite, the other page: the row keeps its place.
        a_scroll_over(&mut cx, &mut panel, &head, over, 0.0, 150.0);
        assert_eq!(carousel_scroll(&head), 150.0);
        across_the_middle(&mut panel);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_chosen, None);
        assert_eq!(carousel_scroll(&head), 150.0, "the same colour grown for the other page lost the row's place");

        // A new favourite, off its own control: back to the start.
        let offers = panel.tb_suggestions.clone();
        panel.tb_color_ended(0, 0x22_A0_60_FF);
        the_palette_lands(&mut cx, &mut panel, 2.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_ne!(panel.tb_suggestions, offers, "the new colour grew the same row, so nothing was tested");
        assert_eq!(carousel_scroll(&head), 0.0, "a new colour's row opened where the old one was left");

        // And the surprise, which is a new favourite too. Its own palette is
        // one the rule grew, and those stand behind the curated ones in the
        // row, so the new row opens on that chip rather than at its start:
        // what it does not do is keep the place the old row was left at.
        a_scroll_over(&mut cx, &mut panel, &head, over, 0.0, 150.0);
        assert_eq!(carousel_scroll(&head), 150.0);
        panel.tb_surprise();
        the_palette_lands(&mut cx, &mut panel, 3.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_ne!(carousel_scroll(&head), 150.0, "the surprise's row opened where the old one was left");
        // And its palette is on the screen, wherever along the row it stands.
        let at = panel.tb_chosen_index().expect("the surprise's palette is marked by no chip");
        assert!(a_chip_shown_whole(&mut cx, &head, at), "the surprise's palette is off the screen");
    }

    /// The two rows are the operator's mockup. "Colours" and the rungs 1 2 3
    /// 4, then "Adjust" with its checkbox and "Roll" with a square die; under
    /// it the four headers "Prim Sec Tert Surf" over the four colour squares,
    /// sharing the width. All of it inside the head at the default sidebar,
    /// and every control of a row standing on that row's one floor. The die
    /// is held to its centre: an icon-only face whose glyph sits off its
    /// middle with a stray letter beside it is the known trap here. A press
    /// on it still rolls.
    ///
    /// Seen failing on the row it replaces, where the die and a seed picker
    /// ended the colours row and the four shared what was left of it.
    #[test]
    fn the_two_rows_are_the_mockup_and_the_die_is_centred() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        // The head at the default sidebar, less the sidebar's own padding.
        let width = DEFAULT_SIDEBAR_WIDTH - 8.0;
        draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
        draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
        let body = head.child(live_id!(tb_body));
        let count_row = body.child(live_id!(tb_count_row));
        let seed_row = body.child(live_id!(tb_seed_row));
        let die = count_row.child(live_id!(tb_random));
        let head_rect = head.area().rect(&cx);
        assert!((head_rect.size.x - width).abs() < 0.5, "the head is {} wide, not {width}", head_rect.size.x);
        let right = head_rect.pos.x + head_rect.size.x - 4.0 + 0.5;

        // The Colours row, left to right, nothing past the head's padding.
        assert_eq!(count_row.child(live_id!(tb_count_name)).text(), "Colours");
        assert_eq!(count_row.child(live_id!(tb_adjust_name)).text(), "Adjust");
        assert_eq!(count_row.child(live_id!(tb_roll_name)).text(), "Roll");
        let across: Vec<(&str, Rect)> = [
            ("Colours", live_id!(tb_count_name)),
            ("1", live_id!(tb_count_1)),
            ("2", live_id!(tb_count_2)),
            ("3", live_id!(tb_count_3)),
            ("4", live_id!(tb_count_4)),
            ("Adjust", live_id!(tb_adjust_name)),
            ("the switch", live_id!(tb_adjust)),
            ("Roll", live_id!(tb_roll_name)),
            ("the die", live_id!(tb_random)),
        ]
        .into_iter()
        .map(|(name, id)| (name, count_row.child(id).area().rect(&cx)))
        .collect();
        for (at, (name, rect)) in across.iter().enumerate() {
            assert!(rect.size.x > 0.0 && rect.size.y > 0.0, "`{name}` drew nothing in the Colours row");
            assert!(rect.pos.x + rect.size.x <= right, "`{name}` runs past the head's padding at the default sidebar");
            if at > 0 {
                let before = across[at - 1].1;
                assert!(rect.pos.x >= before.pos.x + before.size.x - 0.5, "`{name}` overlaps `{}`", across[at - 1].0);
            }
        }

        // The colours row under it: four headers over four squares, equal.
        let names: Vec<String> = TB_COLOR_IDS
            .iter()
            .map(|id| seed_row.child(*id).child(live_id!(tb_color_name)).text())
            .collect();
        assert_eq!(names, ["Prim", "Sec", "Tert", "Surf"], "the headers are not the mockup's");
        let squares: Vec<Rect> = TB_COLOR_IDS
            .iter()
            .map(|id| seed_row.child(*id).child(live_id!(tb_color)).area().rect(&cx))
            .collect();
        let headers: Vec<Rect> = TB_COLOR_IDS
            .iter()
            .map(|id| seed_row.child(*id).child(live_id!(tb_color_name)).area().rect(&cx))
            .collect();
        for (at, (square, header)) in squares.iter().zip(headers.iter()).enumerate() {
            let name = &names[at];
            assert!(square.size.x > 0.0 && square.size.y > 0.0, "`{name}`'s control drew nothing");
            assert!(header.size.y > 0.0, "the `{name}` header drew nothing");
            assert!(header.pos.y + header.size.y <= square.pos.y + 0.5, "the `{name}` header is not over its control");
            assert!(
                header.pos.x >= square.pos.x - 6.0 && header.pos.x <= square.pos.x + square.size.x,
                "the `{name}` header does not stand over its control"
            );
            assert!(square.pos.x + square.size.x <= right, "`{name}` runs past the head's padding");
            assert!(
                (square.pos.y + square.size.y - (squares[0].pos.y + squares[0].size.y)).abs() < 0.5,
                "`{name}` does not stand on the row's floor"
            );
            if at > 0 {
                assert!(square.pos.x >= squares[at - 1].pos.x + squares[at - 1].size.x, "`{name}` overlaps the one before it");
            }
            assert!((square.size.x - squares[0].size.x).abs() < 0.5, "the four colours do not share the row equally");
        }

        // The die: a square, its icon dead centre, no word on it.
        let face = die.area().rect(&cx);
        assert!((face.size.x - face.size.y).abs() < 0.5, "the die's button is {} by {}", face.size.x, face.size.y);
        let button = die.borrow::<crate::Button>().expect("the die is a button");
        let icon = button.draw_icon.area().rect(&cx);
        assert!(icon.size.x > 0.0 && icon.size.y > 0.0, "the die's icon drew nothing");
        let (icon_mid, face_mid) = (icon.pos + icon.size * 0.5, face.pos + face.size * 0.5);
        assert!(
            (icon_mid.x - face_mid.x).abs() <= 0.5 && (icon_mid.y - face_mid.y).abs() <= 0.5,
            "the die's icon sits at {icon_mid:?}, off the button's centre {face_mid:?}"
        );
        assert!((icon.size.x - 12.0).abs() < 0.5, "the die is {} points wide, not 12", icon.size.x);
        drop(button);
        assert_eq!(die.text(), "", "the die carries a word");

        // The heading over the two page sliders is still the whole word.
        let src = panel_source();
        let rows = &src[src.find("tb_rows := View {").expect("the rows")..];
        let first = &rows[..rows.find("tb_saturation := FabSlider").expect("the saturation row")];
        assert!(first.contains("text: \"Surface\""), "the heading over Saturation and Lightness is not \"Surface\"");

        draw_the_theme_head(&mut cx, &mut panel, &head);
        let before = panel.tb_builder.params().palette();
        one_press_on(&mut cx, &mut panel, &head, &die);
        assert_ne!(panel.tb_builder.params().palette(), before, "a press on the die drew nothing new");
        assert_ne!(panel.tb_random_uid, 0);
    }

    /// The section opens grown from the primary and says which square that
    /// is: the seed slot's header in the brighter of the panel's two label
    /// greys and the other three in the dimmer one. No glyph, no outline, no
    /// picker -- the operator took the picker out: "we don't need the
    /// dropdown, we can just use the last color selected from the Prim, Sec,
    /// Tert or Surf".
    #[test]
    fn the_section_opens_grown_from_the_primary_and_the_header_says_so() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Primary, "the section does not open grown from the primary");
        assert_eq!(header_inks(&cx, &head), [true, false, false, false], "the primary's header is not the lit one");
        // And the four words are still the four words.
        let names: Vec<String> = TB_COLOR_IDS
            .iter()
            .map(|id| head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(*id).child(live_id!(tb_color_name)).text())
            .collect();
        assert_eq!(names, TB_COLOR_NAMES);
    }

    /// Which of the four headers is drawn in the brighter grey, in slot
    /// order. A header a count hides answers `false`: it is not drawn at all.
    fn header_inks(cx: &Cx, head: &WidgetRef) -> [bool; 4] {
        let row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
        let mut out = [false; 4];
        for (which, id) in TB_COLOR_IDS.iter().enumerate() {
            let name = row.child(*id).child(live_id!(tb_color_name));
            if name.area().rect(cx).size.y <= 0.0 {
                continue;
            }
            let colour = name.borrow::<Label>().expect("a Label").draw_text.color;
            out[which] = (colour.x - TB_NAME_SEED.x).abs() < 0.01;
        }
        out
    }

    /// Square `which` touched the way a hand touches it: the popover opened
    /// on it, which is the one way of touching a square that need not change
    /// its colour.
    fn a_square_touched(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, which: usize) {
        let uid = head
            .child(live_id!(tb_body))
            .child(live_id!(tb_seed_row))
            .child(TB_COLOR_IDS[which])
            .child(live_id!(tb_color))
            .widget_uid();
        assert_eq!(panel.tb_color_uids[which], uid.0, "square {which} is routed by some other uid");
        let actions = cx.capture_actions(|cx| cx.widget_action(uid, FabColorPickAction::Opened));
        panel.handle_sidebar_actions(cx, &actions);
        panel.tb_suggest_due = false;
        panel.tb_suggest_again();
        draw_the_theme_head(cx, panel, head);
    }

    /// What the carousel is showing, off the control and not off the list
    /// that wrote it.
    fn carousel_chips(head: &WidgetRef) -> Vec<[Vec4f; 4]> {
        let row = the_carousel(head);
        let row = row.borrow::<FabPaletteCarousel>().expect("a carousel");
        (0..row.len()).map(|at| row.chip_colors(at).expect("a chip")).collect()
    }

    fn band(packed: u32) -> Vec4f {
        let rgba = rgba_of(packed);
        vec4(rgba[0], rgba[1], rgba[2], rgba[3])
    }

    /// The colour a square is DRAWN in, off the quad the last draw wrote and
    /// not off the settings that ought to have written it.
    fn a_square_drawn(head: &WidgetRef, which: usize) -> Vec4f {
        let column = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row)).child(TB_COLOR_IDS[which]);
        let control = column.child(live_id!(tb_color));
        let drawn = control.borrow::<FabColorPick>().expect("a colour square").drawn_swatch();
        drawn
    }

    /// A drawn quad's colour as the eight-bit channels it stands for, which
    /// is what "byte for byte" means once a colour has been through a float:
    /// a square and a chip band written from the same packed colour can sit
    /// one ulp apart and still be the same colour on the screen.
    fn drawn_bytes(color: Vec4f) -> [u8; 4] {
        [color.x, color.y, color.z, color.w].map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8)
    }

    /// A chip's seed square is the square above it, on a builder JUST
    /// ENTERED with nothing touched -- the state the section opens in, at
    /// every colour count.
    ///
    /// Seen failing on the house settings: the Prim square drew the role
    /// base the rule had built for the theme files, a dusty pink, while
    /// every chip in the row drew the house favourite, because the row is
    /// grown from the favourite and the squares were drawn from the built
    /// roles. Two answers to "what colour is the primary", a hand's width
    /// apart, before anybody had touched anything.
    ///
    /// Both halves are asked of a real draw: the squares off the quads the
    /// draw wrote, the chips off the carousel control rather than off the
    /// list that filled it.
    #[test]
    fn the_squares_show_the_colours_the_chips_are_grown_from() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        for (at, count) in COLOR_COUNTS.into_iter().enumerate() {
            panel.tb_count_chosen(count);
            // The install the count asks for, taken the whole way, so the
            // draw below is not the one that reads a clock nothing started.
            // A count that installs nothing -- four, which is where the
            // section opened -- asks for no reload and needs none driven.
            panel.tb_settle(&mut cx, at as f64);
            if cx.pending_style_reload {
                the_build_reload_lands(&mut cx, &mut panel, at as f64);
            }
            draw_the_theme_head(&mut cx, &mut panel, &head);
            let params = panel.tb_builder.params();
            let palette = params.palette();
            let what = format!("count={count}");
            // Every square draws the palette's own colour for its slot.
            for slot in SeedSlot::chosen(count) {
                assert_eq!(
                    drawn_bytes(a_square_drawn(&head, slot.index())),
                    palette[slot.index()].to_be_bytes(),
                    "{what}: the {slot:?} square draws something the palette does not hold"
                );
            }
            // And the row is grown from the square it says it is grown from.
            let Some(slot) = panel.tb_row_seed() else {
                assert_eq!(count, 1, "{what}: no carousel");
                continue;
            };
            let seed = slot.seed_of(&params);
            assert_eq!(palette[slot.index()], seed, "{what}: the row is grown from a colour no square holds");
            let chips = carousel_chips(&head);
            assert!(!chips.is_empty(), "{what}: the carousel drew nothing");
            for (at, chip) in chips.iter().enumerate() {
                assert_eq!(
                    drawn_bytes(chip[slot.index()]),
                    drawn_bytes(a_square_drawn(&head, slot.index())),
                    "{what}: chip {at}'s seed square is not the square above it"
                );
            }
        }
    }

    /// Touching a square grows the carousel from the colour in it, and every
    /// chip on it holds that colour in that slot. Touching one moves nothing
    /// in force and installs nothing: it says which of the four the person is
    /// working on and no more.
    ///
    /// Seen failing before the squares said anything, when a dropdown at the
    /// end of the row was the only way to ask.
    #[test]
    fn touching_a_square_grows_the_carousel_from_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let before = panel.tb_builder.params();
        let palette = before.palette();
        let rebuilt = panel.tb_builder.rebuilds();
        let prim = panel.tb_suggestions.clone();
        for (which, slot) in [(1, SeedSlot::Secondary), (2, SeedSlot::Tertiary), (3, SeedSlot::Surface), (0, SeedSlot::Primary)] {
            a_square_touched(&mut cx, &mut panel, &head, which);
            assert_eq!(panel.tb_seed_slot, slot);
            let mut lit = [false; 4];
            lit[which] = true;
            assert_eq!(header_inks(&cx, &head), lit, "{slot:?}: the headers do not say which square the chips follow");
            let seed = slot.seed_of(&panel.tb_builder.params());
            let want = all_suggestions_from(slot, seed, &panel.tb_own_schemes, Schemes::RoundThePick);
            assert_eq!(panel.tb_suggestions, want, "{slot:?}: the carousel is not the row grown from that slot");
            let shown = carousel_chips(&head);
            assert_eq!(shown.len(), want.len(), "{slot:?}: the carousel shows another row");
            assert_eq!(seed, palette[slot.index()] | 0xFF);
            for (at, chip) in shown.iter().enumerate() {
                assert_eq!(chip[slot.index()], band(palette[slot.index()]), "{slot:?}: chip {at} does not hold the seed in its slot");
            }
            // The slot the hand is on goes into the settings -- it is also
            // the colour the page has to be able to be told from -- and
            // nothing else about them moves.
            assert_eq!(panel.tb_builder.params().seed_slot, slot, "{slot:?}: the settings do not hold the slot");
            assert_eq!(
                BuilderParams { seed_slot: before.seed_slot, ..panel.tb_builder.params() },
                before,
                "{slot:?}: touching a square moved the theme"
            );
            panel.tb_settle(&mut cx, 5.0 + which as f64);
            assert_eq!(panel.tb_builder.rebuilds(), rebuilt, "{slot:?}: touching a square installed a theme");
        }
        assert_eq!(panel.tb_suggestions, prim, "the primary again is not the row it started with");
        // The palette in force was a chip of the primary's row, and that row
        // outlines it again.
        assert!(panel.tb_chosen_index().is_some(), "the primary's row lost the chip in force");
    }

    /// The seed follows the hand. A colour edited in its popover makes that
    /// square the one the carousel is grown from, and a colour carried to
    /// another slot takes the seed to the slot it LANDS in -- the carried
    /// colour is what the hand was working on, and the slot it left now holds
    /// somebody else's colour. The row is grown again for whatever that
    /// leaves, and for the other page when the lightness crosses its middle.
    ///
    /// Seen failing on the rule it replaces, where the seed stayed wherever a
    /// dropdown had been left and a square edited somewhere else grew nothing.
    #[test]
    fn the_seed_follows_the_square_the_hand_touched() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let mut now = 10.0;
        let mut lands = |cx: &mut Cx, panel: &mut Tweaker| {
            now += 1.0;
            the_palette_lands(cx, panel, now);
            draw_the_theme_head(cx, panel, &head);
        };

        // Edits, in the popover's two ways: a drag round the wheel, and a
        // release or a typed colour. Either makes that square the seed.
        for which in [1usize, 3, 0, 2] {
            for ended in [false, true] {
                panel.tb_suggest_due = false;
                let colour = crate::theme_tokens::hsl_to_rgb(40.0 + 70.0 * which as f64 + if ended { 20.0 } else { 0.0 }, 0.7, 0.5);
                if ended {
                    panel.tb_color_ended(which, colour);
                } else {
                    panel.tb_color_moving(which, colour);
                }
                let why = format!("square {which}, {}", if ended { "let go" } else { "moving" });
                assert!(panel.tb_suggest_due, "{why}: the row was not owed a regrowth");
                lands(&mut cx, &mut panel);
                assert_eq!(panel.tb_seed_slot, SeedSlot::ALL[which], "{why}: the seed did not follow the hand");
                let mut lit = [false; 4];
                lit[which] = true;
                assert_eq!(header_inks(&cx, &head), lit, "{why}: the headers do not follow the seed");
                assert!(
                    carousel_chips(&head).iter().all(|chip| chip[which] == band(colour)),
                    "{why}: a chip does not hold the colour just edited"
                );
            }
        }

        // Drops. The seed goes with the carried colour, wherever it lands.
        use TbDrop::*;
        for (from, drop, lands_at) in [(0usize, Swap(2), 2usize), (1, Swap(3), 3), (3, Insert(0), 0), (0, Insert(3), 2), (2, Insert(4), 3)] {
            panel.tb_suggest_due = false;
            panel.tb_colors_dropped(from, drop);
            let palette = panel.tb_builder.params().palette();
            lands(&mut cx, &mut panel);
            let why = format!("{from} {drop:?}");
            assert_eq!(panel.tb_seed_slot, SeedSlot::ALL[lands_at], "{why}: the seed did not follow the colour");
            assert!(
                carousel_chips(&head).iter().all(|chip| chip[lands_at] == band(palette[lands_at])),
                "{why}: the chips do not hold the colour it landed on"
            );
        }

        // The lightness asks for nothing, on either side of its middle: the
        // seed is a colour somebody named and the chips grown from it do not
        // depend on the appearance.
        let slot = panel.tb_seed_slot;
        let dark = panel.tb_builder.params().dark();
        let (inside, across) = if dark { (20.0, 80.0) } else { (80.0, 20.0) };
        let row_was = panel.tb_suggestions.clone();
        panel.tb_suggest_due = false;
        panel.tb_gesture_ended(BuildRow::Lightness, inside);
        assert!(!panel.tb_suggest_due, "the lightness inside its half grew the row");
        lands(&mut cx, &mut panel);
        panel.tb_gesture_ended(BuildRow::Lightness, across);
        assert!(!panel.tb_suggest_due, "the lightness across its middle grew the row");
        lands(&mut cx, &mut panel);
        let params = panel.tb_builder.params();
        assert_eq!(panel.tb_suggestions, row_was, "the row moved under a lightness drag");
        assert_eq!(
            panel.tb_suggestions,
            all_suggestions_from(slot, slot.seed_of(&params), &panel.tb_own_schemes, Schemes::RoundThePick)
        );
    }

    /// A PRESS ON THE DIE IS NOT A PRESS ON THE TEXT COLOUR PICKER. The die
    /// does roll the text colour now, by the operator's later ruling, but it
    /// rolls it through `tb_surprise`, from its own seed, and only there;
    /// this is about a text colour arriving by the wrong road, from a menu
    /// that belonged to another picker. Every dropdown drawn from one
    /// template shares ONE popup menu instance, and that menu holds the rows
    /// of whichever dropdown last drew it. The panel has two such dropdowns
    /// -- the theme picker at the top and the text colour picker in the rows
    /// -- and the theme picker's menu drops down OVER the row the die stands
    /// in.
    ///
    /// So a text colour picker that read whatever was in the shared menu
    /// would take a press on the die as a press on one of the theme picker's
    /// rows, and send a `Select` carrying that row's number under its own
    /// uid: a text colour nobody chose, arriving on a roll. The picker may
    /// only read the menu once IT has drawn it.
    #[test]
    fn the_text_colour_picker_does_not_read_the_menu_the_theme_picker_drew() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        let head = the_builder_drawn(&mut cx, &mut panel);
        let theme = head.child(live_id!(theme_pick_row)).child(live_id!(theme_pick));
        let text = the_text_picker(&head);
        assert_ne!(theme.widget_uid(), text.widget_uid(), "the two pickers are one widget");

        // The theme picker opened and drawn: the menu on the screen is its
        // rows, at its place.
        theme.as_drop_down().borrow_mut().expect("a DropDown").set_active(&mut cx);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(
            theme.as_drop_down().borrow().expect("a DropDown").owns_the_menu(&mut cx),
            "the picker that drew the menu does not own it"
        );

        // And now the text colour picker pressed, before a draw of its own:
        // the menu standing on the screen is still the theme picker's, and
        // this picker must not read a press out of it.
        text.as_drop_down().borrow_mut().expect("a DropDown").set_active(&mut cx);
        assert!(
            !text.as_drop_down().borrow().expect("a DropDown").owns_the_menu(&mut cx),
            "the text colour picker reads the rows the theme picker drew"
        );
        // Drawn, it owns the menu again and answers as it always did.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(
            text.as_drop_down().borrow().expect("a DropDown").owns_the_menu(&mut cx),
            "a picker that has drawn its own menu still cannot read it"
        );
    }

    /// The text colour picker, as the panel addresses it.
    fn the_text_picker(head: &WidgetRef) -> WidgetRef {
        head.child(live_id!(tb_body)).child(live_id!(tb_rows)).child(live_id!(tb_text_color_row)).child(live_id!(tb_text_color))
    }

    /// Entry `entry` chosen off the text colour picker, routed the way the
    /// menu's choice arrives.
    fn a_text_colour_picked(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, entry: usize, now: f64) {
        let uid = the_text_picker(head).widget_uid();
        assert_eq!(panel.tb_text_color_uid, uid.0, "the text colour picker is routed by some other uid");
        let actions = cx.capture_actions(|cx| cx.widget_action(uid, DropDownAction::Select(entry)));
        panel.handle_sidebar_actions(cx, &actions);
        panel.tb_settle(cx, now);
        // The reload dance, where there is one to do: two slots of a
        // single-hue palette make the same theme, and an apply with nothing
        // to do asks for no reload to land.
        if std::mem::take(&mut cx.pending_style_reload) {
            cx.pending_live_edit_request = false;
            cx.with_vm(|vm| vm.with_reload(crate::script_mod));
            panel.tb_module_rebuilt();
            panel.tb_settle(cx, now);
        }
        draw_the_theme_head(cx, panel, head);
    }

    /// The text colour picker lists no colour first and then the slots the
    /// count chooses, opens on None -- which is the theme the builder has
    /// always made -- and each choice reaches the settings and goes on at
    /// once, since a person asking what colour the words are is looking at
    /// the words.
    #[test]
    fn the_text_colour_picker_lists_none_and_the_slots_the_count_chooses() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let picker = the_text_picker(&head);
        assert_eq!(panel.tb_builder.params().text_color, None, "the section does not open on words with no colour");
        assert_eq!(picker.as_drop_down().selected_item(), 0);
        assert_eq!(picker.as_drop_down().selected_label(), "None");
        assert_ne!(panel.tb_text_color_uid, 0, "the picker draws and is routed nowhere");
        let drop_down = picker.as_drop_down();
        let mut listed = Vec::new();
        for entry in 0..6 {
            drop_down.set_selected_item(&mut cx, entry);
            listed.push(drop_down.selected_label());
        }
        assert_eq!(listed, ["None", "Prim", "Sec", "Tert", "Surf", "Surf"]);
        // Every count lists None and its own slots, and the two directions
        // agree on every entry.
        for count in COLOR_COUNTS {
            assert_eq!(tb_text_labels(count).len(), SeedSlot::chosen(count).len() + 1);
            assert_eq!(tb_text_labels(count)[0], "None");
            assert_eq!(tb_text_entry_at(None, count), 0);
            assert_eq!(tb_text_of_entry_at(0, count), None);
            for (at, slot) in SeedSlot::chosen(count).into_iter().enumerate() {
                assert_eq!(tb_text_of_entry_at(at + 1, count), Some(slot));
                assert_eq!(tb_text_entry_at(Some(slot), count), at + 1);
                assert_eq!(tb_text_labels(count)[at + 1], TB_SEED_LABELS[slot.index()]);
            }
            // A slot the count derives has no entry and reads as None.
            for slot in SeedSlot::ALL.into_iter().filter(|slot| !slot.chosen_at(count)) {
                assert_eq!(tb_text_entry_at(Some(slot), count), 0, "{count}: {slot:?} is listed");
            }
        }
        // Each entry reaches the settings, and the theme goes on at once.
        let rebuilt = panel.tb_builder.rebuilds();
        for (entry, slot) in [(1, SeedSlot::Primary), (2, SeedSlot::Secondary), (3, SeedSlot::Tertiary), (4, SeedSlot::Surface)] {
            a_text_colour_picked(&mut cx, &mut panel, &head, entry, 1.0 + entry as f64);
            assert_eq!(panel.tb_builder.params().text_color, Some(slot));
            assert_eq!(the_text_picker(&head).as_drop_down().selected_item(), entry);
        }
        assert!(panel.tb_builder.rebuilds() > rebuilt, "choosing a text colour installed nothing");
        a_text_colour_picked(&mut cx, &mut panel, &head, 0, 9.0);
        assert_eq!(panel.tb_builder.params().text_color, None, "None did not take the colour off");
    }

    /// The tint row is off while the words have no colour, and on the moment
    /// a slot is chosen. The first slot brings the tint up with it, so that
    /// the picker does something that can be seen; a tint somebody set is
    /// kept through None and comes back with the next slot.
    #[test]
    fn the_tint_row_waits_for_a_text_colour_and_keeps_what_was_set() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let tint = the_row(&head, BuildRow::TextTint).as_fab_slider();
        assert!(!tint.borrow().expect("a slider row").enabled(), "the tint answers with no colour chosen");
        assert_eq!(panel.tb_builder.params().text_tint, 0.0);
        // A slot: the row comes on, at a tint that can be seen.
        a_text_colour_picked(&mut cx, &mut panel, &head, 2, 1.0);
        assert!(tint.borrow().expect("a slider row").enabled(), "the tint stayed off under a colour");
        assert_eq!(panel.tb_builder.params().text_tint, TB_FIRST_TINT);
        assert!((tint.value() - TB_FIRST_TINT * 100.0).abs() < 1e-9, "the row is not on the tint in force");
        // Moved by hand, then off and on again: the number is kept.
        panel.tb_gesture_ended(BuildRow::TextTint, 72.0);
        assert!((panel.tb_builder.params().text_tint - 0.72).abs() < 1e-9);
        a_text_colour_picked(&mut cx, &mut panel, &head, 0, 2.0);
        assert!(!tint.borrow().expect("a slider row").enabled(), "the tint stayed on with no colour");
        assert!((panel.tb_builder.params().text_tint - 0.72).abs() < 1e-9, "None threw the tint away");
        a_text_colour_picked(&mut cx, &mut panel, &head, 1, 3.0);
        assert!((panel.tb_builder.params().text_tint - 0.72).abs() < 1e-9, "a second slot moved the tint somebody set");
    }

    /// The tint is a slot and not a colour, so a colour carried onto the
    /// slot the words are tinted from retints them, and the picker stays
    /// where it was. And a count that derives the slot takes the colour off
    /// the words rather than moving it to a colour nobody chose.
    #[test]
    fn the_text_colour_follows_its_slot_and_the_count() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        // Four hues that are four hues: a single-hue palette would tint the
        // words the same from any slot, which is right and tests nothing.
        let params = panel.tb_builder.params();
        panel.tb_row_set(params.with_palette([0x2060E0FF, 0xE8730CFF, 0x30B050FF, params.palette()[3]]));
        panel.tb_built_changed();
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        a_text_colour_picked(&mut cx, &mut panel, &head, 2, 2.0);
        assert_eq!(panel.tb_builder.params().text_color, Some(SeedSlot::Secondary));
        let hue = |panel: &Tweaker| {
            let built = panel.tb_builder.built().expect("a built theme");
            crate::theme_tokens::rgb_to_hsl(built.color("color_text").expect("the body ink")).0
        };
        let before = hue(&panel);
        // The secondary and the tertiary trade places: the words follow the
        // slot and take the colour that is in it now.
        panel.tb_colors_dropped(2, TbDrop::Swap(1));
        the_palette_lands(&mut cx, &mut panel, 3.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_builder.params().text_color, Some(SeedSlot::Secondary), "the drag carried the choice off its slot");
        assert!((hue(&panel) - before).abs() > 1.0, "the words did not follow the colour into the slot");
        assert_eq!(the_text_picker(&head).as_drop_down().selected_item(), 2);
        // Two colours: the secondary is derived there, so the words go back
        // to having no colour of their own.
        panel.tb_count_chosen(2);
        the_palette_lands(&mut cx, &mut panel, 4.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_builder.params().text_color, None, "the words kept a slot the count derives");
        assert_eq!(the_text_picker(&head).as_drop_down().selected_item(), 0);
        assert_eq!(the_text_picker(&head).as_drop_down().selected_label(), "None");
    }

    /// One colour takes the carousel away, and it is the only thing that
    /// does now that the picker and its "None" are gone.
    ///
    /// At a palette of one there is nothing to suggest -- every chip would be
    /// one square, the very square that is already on the screen above it --
    /// so the row draws nothing, takes no room and routes nothing. Colours,
    /// Adjust and Roll stay where they are and the die still rolls the one
    /// colour; and leaving one colour brings the row back, grown from what is
    /// in force then.
    ///
    /// Seen failing with a row of identical one-square chips.
    #[test]
    fn one_colour_hides_the_carousel_and_nothing_else_does() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let body = head.child(live_id!(tb_body));
        let seed_row = body.child(live_id!(tb_seed_row));
        let count_row = body.child(live_id!(tb_count_row));
        let row_rect = |cx: &Cx| seed_row.area().rect(cx);
        let rows_rect = |cx: &Cx| body.child(live_id!(tb_rows)).area().rect(cx);
        let shown_gap = rows_rect(&cx).pos.y - (row_rect(&cx).pos.y + row_rect(&cx).size.y);
        assert!(shown_gap > 80.0, "the carousel was not between the row and the settings to begin with: {shown_gap}");

        a_count_pressed(&mut cx, &mut panel, &head, 1, 1.0);
        for (what, rect) in [
            ("the strip", the_strip(&head).area().rect(&cx)),
            ("the carousel", the_carousel(&head).area().rect(&cx)),
            ("the back arrow", the_arrow(&head, false).area().rect(&cx)),
            ("the arrow on", the_arrow(&head, true).area().rect(&cx)),
        ] {
            assert!(rect.size.x == 0.0 && rect.size.y == 0.0, "{what} still draws at one colour: {rect:?}");
        }
        assert!(!the_strip(&head).visible() && !the_carousel(&head).visible(), "the strip was never hidden");
        assert_eq!(
            [panel.tb_carousel_uid, panel.tb_strip_prev_uid, panel.tb_strip_next_uid],
            [0; 3],
            "a route into the hidden row is still open"
        );
        assert!(panel.tb_suggestions.is_empty(), "the hidden row is still grown");
        assert_eq!(panel.tb_chosen, None, "the hidden row still has a chip chosen");
        let gap = rows_rect(&cx).pos.y - (row_rect(&cx).pos.y + row_rect(&cx).size.y);
        assert!((0.0..=4.0).contains(&gap), "{gap} points stand between the row and the settings: the hidden carousel takes room");
        // Nothing regrows it while it is hidden.
        panel.tb_color_ended(0, 0xD0_40_80_FF);
        assert!(!panel.tb_suggest_due, "an edit grew a hidden row");
        // The die rolls how many colours there are, so it can end one
        // colour and always asks for the row again: what keeps it away is
        // the count, not the asking. Held by its own lock, the count stays
        // at one and the row stays hidden and ungrown.
        panel.tb_locks[the_palette_lock()] = true;
        panel.tb_surprise();
        assert_eq!(panel.tb_builder.params().color_count, 1, "the die moved a count its lock was holding");
        the_palette_lands(&mut cx, &mut panel, 2.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(panel.tb_suggestions.is_empty(), "something grew the hidden row");
        assert_eq!(
            [panel.tb_carousel_uid, panel.tb_strip_prev_uid, panel.tb_strip_next_uid],
            [0; 3],
            "a route into the hidden row opened again"
        );
        panel.tb_locks[the_palette_lock()] = false;

        // Adjust and Roll stay exactly where they were, words and all, and
        // the die still rolls.
        assert_eq!(count_row.child(live_id!(tb_adjust_name)).text(), TB_ADJUST_HEADER);
        assert_eq!(count_row.child(live_id!(tb_roll_name)).text(), TB_ROLL_HEADER);
        let die = count_row.child(live_id!(tb_random));
        assert!(die.area().rect(&cx).size.x > 0.0, "the die went with the carousel");
        assert!(count_row.child(live_id!(tb_adjust)).area().rect(&cx).size.x > 0.0, "the switch went with the carousel");
        let before = panel.tb_builder.params().palette()[0];
        one_press_on(&mut cx, &mut panel, &head, &die);
        the_palette_lands(&mut cx, &mut panel, 3.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let rolled = panel.tb_builder.params();
        assert_ne!(rolled.palette()[0], before, "the die rolled nothing at one colour");
        // The die rolls how many colours there are as well, so the row comes
        // back exactly when the roll leaves more than one and stays away
        // when it does not: a row nobody can see is never grown.
        assert_eq!(
            panel.tb_suggestions.is_empty(),
            rolled.color_count == 1,
            "the row and the count the die rolled disagree at {} colour(s)",
            rolled.color_count
        );
        if rolled.color_count != 1 {
            a_count_pressed(&mut cx, &mut panel, &head, 1, 3.5);
            assert!(panel.tb_suggestions.is_empty(), "the row came back at one colour");
        }

        // Two colours: the row back, grown from the colour in force now.
        a_count_pressed(&mut cx, &mut panel, &head, 2, 4.0);
        let params = panel.tb_builder.params();
        assert_eq!(panel.tb_seed_slot, SeedSlot::Primary);
        assert_eq!(
            panel.tb_suggestions,
            all_suggestions_for(2, SeedSlot::Primary, params.favourite, params.dark(), &panel.tb_own_schemes, Schemes::RoundThePick),
            "the row that came back is not the one two colours grows now"
        );
        let carousel = the_carousel(&head).area().rect(&cx);
        assert!(carousel.size.x > 0.0 && carousel.size.y > 0.0, "the carousel did not come back");
        assert_ne!(panel.tb_carousel_uid, 0, "the carousel came back routed nowhere");
        let gap = rows_rect(&cx).pos.y - (row_rect(&cx).pos.y + row_rect(&cx).size.y);
        assert!((gap - shown_gap).abs() < 0.5, "the carousel came back at another height");

        // A count that hides the seed's slot puts it back on the primary.
        a_count_pressed(&mut cx, &mut panel, &head, 4, 5.0);
        a_square_touched(&mut cx, &mut panel, &head, 2);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Tertiary);
        a_count_pressed(&mut cx, &mut panel, &head, 3, 6.0);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Primary, "the seed stayed on a slot the count derives");
        assert_eq!(header_inks(&cx, &head), [true, false, false, false]);
    }

    /// The row reads as a carousel: an arrow at each of its ends, a page of
    /// whole chips per press, and each arrow dimmed and deaf at the end it
    /// points at -- both of them where the window holds every chip. The chips
    /// keep their own size; it is the row that is a little narrower for the
    /// arrows, and the default sidebar still shows eight of them.
    ///
    /// Seen failing with a row that answered a drag, a wheel and the arrow
    /// keys and showed none of it: the operator went looking for the arrows
    /// before he found the drag.
    #[test]
    fn the_carousel_has_an_arrow_at_each_end_and_pages_by_them() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let width = DEFAULT_SIDEBAR_WIDTH - 8.0;
        let redraw = |cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef| {
            // Twice: the arrows are drawn off the window the row was last
            // drawn in, so a width that is new this frame is theirs the next.
            draw_the_theme_head_at(cx, panel, head, width);
            draw_the_theme_head_at(cx, panel, head, width);
        };
        redraw(&mut cx, &mut panel, &head);
        let back = the_arrow(&head, false);
        let on = the_arrow(&head, true);
        let strip = the_strip(&head).area().rect(&cx);
        let row = the_carousel(&head).area().rect(&cx);
        let back_face = back.area().rect(&cx);
        let on_face = on.area().rect(&cx);
        assert!(back_face.size.x > 0.0 && on_face.size.x > 0.0, "an arrow never drew");
        assert_eq!(back.text(), "\u{2039}", "the back arrow wears something other than the panel's chevron");
        assert_eq!(on.text(), "\u{203a}", "the arrow on wears something other than the panel's chevron");
        // One at each end with the row between them, and the whole of it
        // inside the strip: nothing hangs off the sidebar.
        assert!(back_face.pos.x + back_face.size.x <= row.pos.x + 0.5, "the back arrow does not stand in front of the row");
        assert!(row.pos.x + row.size.x <= on_face.pos.x + 0.5, "the arrow on does not stand after the row");
        assert!(
            back_face.pos.x >= strip.pos.x - 0.5 && on_face.pos.x + on_face.size.x <= strip.pos.x + strip.size.x + 0.5,
            "the arrows hang off the strip: {back_face:?} {on_face:?} in {strip:?}"
        );

        // The chips are what they always were, and enough of them still show.
        let chip = the_carousel(&head)
            .borrow::<FabPaletteCarousel>()
            .expect("a carousel")
            .chip_rect(&cx, 0)
            .expect("a first chip");
        assert!((chip.size.x - 22.0).abs() < 0.5 && (chip.size.y - 88.0).abs() < 0.5, "the arrows resized the chips: {chip:?}");
        let offers = panel.tb_suggestions.len();
        let whole = (0..offers).filter(|index| a_chip_shown_whole(&mut cx, &head, *index)).count();
        assert!(whole >= 8, "only {whole} chips stand in the row at the default sidebar");

        // At the start: the back arrow is dimmed, and deaf as well as dim.
        assert!(back.disabled(&cx), "the back arrow is live at the row's start");
        assert!(!on.disabled(&cx), "the arrow on is dimmed with the row's far end off the screen");
        let answered = a_press_on(&mut cx, &mut panel, &head, &back);
        redraw(&mut cx, &mut panel, &head);
        assert_eq!(carousel_scroll(&head), 0.0, "the dimmed arrow moved the row");
        assert!(
            !answered
                .iter()
                .any(|action| matches!(action.as_widget_action().map(|a| a.cast::<ButtonAction>()), Some(ButtonAction::Clicked(_)))),
            "the dimmed arrow answered the press"
        );

        // A page on is the whole chips the window was holding.
        one_press_on(&mut cx, &mut panel, &head, &on);
        redraw(&mut cx, &mut panel, &head);
        let paged = carousel_scroll(&head);
        assert!((paged - whole as f64 * 25.0).abs() < 0.5, "a page of {whole} chips moved the row {paged}");
        assert!(!back.disabled(&cx), "the back arrow stayed dimmed once the row had moved");

        // On to the far end, where it stops and the arrow goes out.
        for _ in 0..offers {
            if on.disabled(&cx) {
                break;
            }
            one_press_on(&mut cx, &mut panel, &head, &on);
            redraw(&mut cx, &mut panel, &head);
        }
        let far = the_carousel(&head).borrow::<FabPaletteCarousel>().expect("a carousel").max_scroll(&cx);
        assert!(far > 0.0, "the house favourite's row fits the default sidebar, so nothing below is about scrolling");
        assert!((carousel_scroll(&head) - far).abs() < 0.5, "paging on did not stop at the row's far end");
        assert!(on.disabled(&cx), "the arrow on is live at the row's far end");
        a_press_on(&mut cx, &mut panel, &head, &on);
        redraw(&mut cx, &mut panel, &head);
        assert!((carousel_scroll(&head) - far).abs() < 0.5, "the dimmed arrow carried the row past its end");
        one_press_on(&mut cx, &mut panel, &head, &back);
        redraw(&mut cx, &mut panel, &head);
        assert!(carousel_scroll(&head) < far - 0.5, "the back arrow did not bring the row back");

        // A window wide enough for every chip: both arrows out, because there
        // is nowhere to go either way. How wide that is depends on how many
        // chips the colour found, and a row that leads with every match out
        // of the book runs a good deal longer than the rule's own two dozen,
        // so the width is measured rather than named.
        draw_the_theme_head_at(&mut cx, &mut panel, &head, 4000.0);
        draw_the_theme_head_at(&mut cx, &mut panel, &head, 4000.0);
        let over = the_carousel(&head).borrow::<FabPaletteCarousel>().expect("a carousel").max_scroll(&cx);
        let wide = 4000.0 + over + 100.0;
        draw_the_theme_head_at(&mut cx, &mut panel, &head, wide);
        draw_the_theme_head_at(&mut cx, &mut panel, &head, wide);
        assert_eq!(
            the_carousel(&head).borrow::<FabPaletteCarousel>().expect("a carousel").max_scroll(&cx),
            0.0,
            "the window does not hold the whole row even at {wide} points"
        );
        assert!(back.disabled(&cx) && on.disabled(&cx), "an arrow is live over a row the window holds whole");
    }

    /// The die rolls the four colours as the surprise always did, puts the
    /// seed back on the primary -- nobody touched a square, and all four
    /// colours it rolled are new -- and grows the carousel from it.
    ///
    /// How many colours there are is rolled with them, so the row it grows
    /// is the row for the count that came up: another count is another row
    /// of chips, not the same one in other colours.
    #[test]
    fn the_die_rolls_the_four_and_grows_the_carousel_from_the_primary() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        a_square_touched(&mut cx, &mut panel, &head, 2);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Tertiary);
        let before = panel.tb_builder.params().palette();
        let die = head.child(live_id!(tb_body)).child(live_id!(tb_count_row)).child(live_id!(tb_random));
        one_press_on(&mut cx, &mut panel, &head, &die);
        assert_ne!(panel.tb_builder.params().palette(), before, "the die rolled nothing");
        assert_eq!(panel.tb_seed_slot, SeedSlot::Primary, "the die left the seed on a square nobody touched");
        assert!(panel.tb_suggest_due, "the die left the row as it was");
        the_palette_lands(&mut cx, &mut panel, 30.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(header_inks(&cx, &head), [true, false, false, false]);
        let params = panel.tb_builder.params();
        let palette = params.palette();
        let grown = (params.color_count > 1)
            .then(|| {
                all_suggestions_for(
                    params.color_count,
                    SeedSlot::Primary,
                    palette[0],
                    params.dark(),
                    &panel.tb_own_schemes,
                    Schemes::RoundThePick,
                )
            })
            .unwrap_or_default();
        assert_eq!(panel.tb_suggestions, grown, "the row is not the one the rolled count and primary ask for");
        assert!(carousel_chips(&head).iter().all(|chip| chip[0] == band(palette[0])), "a chip does not hold the rolled primary");
    }

    /// The "Adjust" switch, which the operator asked for by name off the
    /// colour-scheme page this matching was ported from: "let's just add that
    /// checkbox to our thing".
    ///
    /// On, which is how it opens, a chip off the book is laid round the
    /// colour picked: its seed square is the pick exactly. Off, the same chip
    /// shows the combination in the colours the book wrote down, and pressing
    /// it puts those four colours on, the pick with them. The chips the rule
    /// GROWS have no written form to show instead, so they are the same chips
    /// in both positions. Either way the carousel is grown again on the press.
    #[test]
    fn the_adjust_switch_shows_a_list_chip_as_written_and_back() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        // A colour off the book, so the book has something to offer.
        let known = COMBINATIONS.iter().find(|row| row.len() == 4).expect("a four")[0] | 0xFF;
        panel.tb_color_ended(0, known);
        the_palette_lands(&mut cx, &mut panel, 5.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(panel.tb_adjust, "the switch does not open on");
        let switch = head.child(live_id!(tb_body)).child(live_id!(tb_count_row)).child(live_id!(tb_adjust));
        assert!(switch.borrow::<CheckBox>().expect("a CheckBox").active(&cx), "the switch is drawn off");
        let pick = panel.tb_builder.params().palette()[0];
        assert_eq!(pick, known);

        let book = |panel: &Tweaker| -> (usize, Suggestion) {
            panel
                .tb_suggestions
                .iter()
                .enumerate()
                .find(|(_, offer)| offer.label.starts_with(COMBINATION_LABEL))
                .map(|(at, offer)| (at, offer.clone()))
                .expect("the book offered nothing for a colour of its own")
        };
        let grown = |panel: &Tweaker| -> Vec<Suggestion> {
            panel.tb_suggestions.iter().filter(|offer| offer.harmony.is_some()).cloned().collect()
        };
        let was_grown = grown(&panel);
        assert!(!was_grown.is_empty());
        assert_eq!(book(&panel).1.colors[0], pick, "the switch is on and the book chip does not hold the pick");

        // Off: the book's own rows, and the grown chips untouched.
        a_switch_pressed(&mut cx, &mut panel, &head, false);
        assert!(!panel.tb_adjust);
        let (at, as_written) = book(&panel);
        // The three accents are the book's own values, byte for byte. The
        // fourth square is that row's remaining colour shown at the house
        // page lightness, which is what every chip shows a background as --
        // how light a page is belongs to the lightness slider.
        assert!(
            COMBINATIONS.iter().any(|row| {
                as_written.colors[..3].iter().all(|colour| row.iter().any(|written| written | 0xFF == *colour))
            }),
            "the chip's accents are not one of the book's rows, colour for colour: {:08X?}",
            as_written.colors
        );
        assert_eq!(grown(&panel), was_grown, "the switch moved a chip the rule grew");

        // And pressing it puts those four colours on.
        a_press_on_chip(&mut cx, &mut panel, &head, at);
        the_palette_lands(&mut cx, &mut panel, 25.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(panel.tb_builder.params().palette(), as_written.colors, "the chip did not put its own colours on");

        // On again: the book chip is laid round whatever is picked now.
        a_switch_pressed(&mut cx, &mut panel, &head, true);
        assert!(panel.tb_adjust);
        let seed = panel.tb_seed_slot;
        let now = panel.tb_builder.params().palette()[seed.index()];
        assert_eq!(book(&panel).1.colors[seed.index()], now, "back on, the book chip does not hold the pick");
    }

    /// The "Adjust" switch pressed, routed the way a checkbox's change
    /// arrives, under the uid the panel captured when it drew it.
    fn a_switch_pressed(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, on: bool) {
        let uid = head.child(live_id!(tb_body)).child(live_id!(tb_count_row)).child(live_id!(tb_adjust)).widget_uid();
        assert_eq!(panel.tb_adjust_uid, uid.0, "the switch is routed by some other uid");
        let actions = cx.capture_actions(|cx| cx.widget_action(uid, CheckBoxAction::Change(on)));
        panel.handle_sidebar_actions(cx, &actions);
        draw_the_theme_head(cx, panel, head);
    }

    /// A person's own colour schemes are offered after the ones the rule
    /// grew, and one is chosen like any other.
    #[test]
    fn a_palette_file_of_their_own_is_offered_after_the_ones_the_rule_grew() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let store = a_store_of_its_own(&mut panel);
        // One scheme built round the house favourite so that it is found
        // first, one round a colour nowhere near it -- which the reach
        // offers behind it, a file of two being shorter than the floor it
        // fills -- and a note and a bad line so that neither stops the file
        // being read.
        let favourite = BuilderParams::house(true).favourite;
        std::fs::write(
            store.dir.join(crate::theme_store::PALETTES_FILE),
            format!(
                "# the ones I keep\r\n#{:06X} #E08A2A #2AE0A0\r\nnot a colour at all\r\n#7A2020 #20207A #207A20\r\n",
                favourite >> 8
            ),
        )
        .expect("a palette file to read back");

        let head = the_builder_drawn(&mut cx, &mut panel);
        assert_eq!(panel.tb_own_schemes.len(), 2, "the file was not read, or a bad line took the rest with it");
        let own: Vec<usize> = panel
            .tb_suggestions
            .iter()
            .enumerate()
            .filter(|(_, offer)| offer.label == OWN_LABEL)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(own.len(), 2, "the file of two was not offered whole");
        let first_own = own[0];
        assert_eq!(
            panel.tb_suggestions[first_own].colors[1] | 0xFF,
            0xE08A2AFF,
            "the scheme built round the favourite does not lead their own"
        );
        assert!(
            panel.tb_suggestions[..first_own]
                .iter()
                .all(|offer| offer.label != OWN_LABEL),
            "a scheme of theirs stands before the ones the rule grew"
        );

        // And it is pressable like any other, wherever along the row it is.
        a_press_on_chip(&mut cx, &mut panel, &head, first_own);
        assert_eq!(panel.tb_chosen_index(), Some(first_own));
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), Some(first_own), "the scheme of their own is not the chip outlined");

        // Left and entered again, the file is read again rather than kept.
        panel.toggle_theme_builder(&mut cx);
        assert!(panel.tb_own_schemes.is_empty(), "the schemes outlived the section that read them");
        std::fs::remove_file(store.dir.join(crate::theme_store::PALETTES_FILE)).expect("the file to go");
        panel.toggle_theme_builder(&mut cx);
        assert!(panel.tb_own_schemes.is_empty(), "a file that is gone is still being offered");
        assert!(
            panel.tb_suggestions.iter().all(|offer| offer.label != OWN_LABEL),
            "a scheme from a file that no longer exists is still on the strip"
        );
    }

    /// Every kind of palette on the row is outlined while it is in force,
    /// and named by its tooltip while a hand rests on it.
    ///
    /// The six harmonies are the first six of the chips the RULE grew --
    /// which stand behind the curated ones in the row -- and there is no
    /// harmony picker beside them, and nothing under the row names the
    /// palette, so a palette out of the book or out of the person's own file
    /// is told by its outline or by nothing. The row opens with nothing
    /// outlined; a plain harmony, a combination and a scheme of their own are
    /// each outlined once pressed; and a palette whose colours were then
    /// edited by hand is outlined by no chip at all -- never the chip it
    /// started from.
    #[test]
    fn every_kind_of_palette_is_outlined_while_it_is_in_force() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let store = a_store_of_its_own(&mut panel);
        let head = the_builder_drawn(&mut cx, &mut panel);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        // Nothing chosen and nothing moved: nothing is outlined.
        assert_eq!(carousel_chosen(&head), None, "an untouched builder outlines a palette nobody chose");
        // The rule's own first six are the six harmonies, in their plain form
        // and by their own names, so they are what the picker used to be.
        let rule: Vec<usize> = panel
            .tb_suggestions
            .iter()
            .enumerate()
            .filter(|(_, offer)| offer.harmony.is_some())
            .map(|(at, _)| at)
            .collect();
        for (step, harmony) in Harmony::ALL.iter().enumerate() {
            let at = rule[step];
            let offer = &panel.tb_suggestions[at];
            assert_eq!((offer.harmony, offer.mood), (Some(*harmony), None), "chip {at} is not the plain {harmony:?}");
        }
        let plain = rule[5];
        a_press_on_chip(&mut cx, &mut panel, &head, plain);
        the_palette_lands(&mut cx, &mut panel, 0.5);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), Some(plain), "the plain harmony pressed is not the chip outlined");

        // A colour lifted out of the book, so that the strip has a
        // combination on it to press.
        panel.tb_color_ended(0, crate::theme_combinations::COMBINATIONS[0][0]);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        // Drawn before a hand can reach it, as a new row always is: the draw
        // is what puts the new row back at its start.
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let at = panel
            .tb_suggestions
            .iter()
            .position(|offer| offer.label.starts_with(COMBINATION_LABEL))
            .expect("a colour out of the book found no combination");
        let named = panel.tb_suggestions[at].label.clone();
        a_press_on_chip(&mut cx, &mut panel, &head, at);
        assert_eq!(panel.tb_chosen_index(), Some(at));
        the_palette_lands(&mut cx, &mut panel, 2.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), Some(at), "the combination in force is not the chip outlined");
        // Its name is on the tooltip over it, and only over it.
        let rect = a_chip_in_view(&mut cx, &mut panel, &head, at);
        let (over, said) = panel
            .tb_chip_tip(&cx, &sidebar, rect.pos + rect.size * 0.5)
            .expect("the chip in force has no tooltip");
        assert_eq!(said, named, "the tooltip names some other palette than the chip under it");
        assert!((over.pos.x - rect.pos.x).abs() < 0.5, "the tooltip is over some other chip");
        assert_eq!(
            panel.tb_chip_tip(&cx, &sidebar, rect.pos + dvec2(rect.size.x + 1.5, 40.0)),
            None,
            "the gap beside a chip has a tooltip"
        );
        // The four controls show the four colours of the chip, exactly.
        let row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
        for (which, id) in TB_COLOR_IDS.iter().enumerate() {
            let shown = row
                .child(*id)
                .child(live_id!(tb_color))
                .borrow::<FabColorPick>()
                .expect("a colour control")
                .rgba();
            assert_eq!(
                packed_of(shown) | 0xFF,
                panel.tb_suggestions[at].colors[which] | 0xFF,
                "the {} control is not showing the chip's {} colour",
                TB_COLOR_NAMES[which],
                TB_COLOR_NAMES[which]
            );
        }

        // Its surface edited by hand: their own palette now, and the
        // combination's outline comes off.
        panel.tb_color_ended(3, 0x2A_40_60_FF);
        the_palette_lands(&mut cx, &mut panel, 3.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), None, "an edited palette is still outlined as the combination");
        assert_eq!(panel.tb_builder.params().palette()[3], 0x2A_40_60_FF);

        // And one of the person's own does what a combination does. The
        // section is left and entered again to read the file, which puts the
        // controls back on the house settings -- so the scheme is built round
        // the favourite those have.
        let favourite = BuilderParams::house(true).favourite;
        std::fs::write(
            store.dir.join(crate::theme_store::PALETTES_FILE),
            format!("#{:06X} #E08A2A #2AE0A0 #6A6E5A\r\n", favourite >> 8),
        )
        .expect("a palette file to read back");
        panel.toggle_theme_builder(&mut cx);
        panel.toggle_theme_builder(&mut cx);
        assert_eq!(panel.tb_builder.params().favourite, favourite, "the section came back on some other colour");
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), None, "the section came back with a palette outlined");
        let at = panel
            .tb_suggestions
            .iter()
            .position(|offer| offer.label == OWN_LABEL)
            .expect("the scheme built round the favourite was not offered");
        a_press_on_chip(&mut cx, &mut panel, &head, at);
        the_palette_lands(&mut cx, &mut panel, 4.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert_eq!(carousel_chosen(&head), Some(at), "the scheme of their own is not the chip outlined");
    }

    /// "Save as" while a built theme is in force saves THAT theme.
    ///
    /// What is written is the snapshot of what is on the screen, and under a
    /// built theme that screen is the built one: the re-derived palette, the
    /// tinted grounds, the whole surface ladder, and the four dimensions.
    /// The round trip is the proof -- save, leave, go somewhere else, pick
    /// the saved row -- because a save that only looked right until the next
    /// press is exactly the fault the mix had.
    ///
    /// What a saved theme CANNOT hold is a token that is neither a colour
    /// nor a number: the store refuses to carry anything else through its
    /// file, on purpose, because a value read from a file is pasted into a
    /// generated script. So the Insets and the TextStyles that the base
    /// theme derives from `space_factor` and `font_size_base` come back the
    /// library's own. Every colour and every number -- which is the palette,
    /// the ladder, `corner_radius`, `space_factor` and the whole type scale
    /// in points -- comes back exactly, and that is what is asserted.
    #[test]
    fn saving_over_a_built_theme_saves_that_theme() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        open_the_build_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        // Everything moved, so that a theme that lost any of it is caught.
        a_palette_grown_from(&mut panel, 0x22_A0_60_FF, Harmony::Split);
        panel.tb_gesture_ended(BuildRow::Saturation, 90.0);
        panel.tb_gesture_ended(BuildRow::Lightness, 70.0);
        panel.tb_gesture_ended(BuildRow::Spacing, 9.0);
        panel.tb_gesture_ended(BuildRow::Roundness, 7.5);
        panel.tb_gesture_ended(BuildRow::FontSize, 12.0);
        panel.tb_gesture_ended(BuildRow::FontContrast, 4.0);
        panel.tb_settle(&mut cx, 1.0);
        the_build_reload_lands(&mut cx, &mut panel, 1.0);
        let built = theme_tokens_now(&mut cx);
        assert_eq!(
            built.iter().find(|(name, _)| name == "corner_radius").map(|(_, v)| v.as_str()),
            Some("7.5"),
            "the built theme is not the theme in force"
        );

        panel.theme_name = "grown".to_string();
        panel.save_theme_as(&mut cx);
        assert_eq!(
            panel.theme_saved(),
            Some("grown"),
            "the save did not take: {}",
            panel.theme_msg
        );
        assert!(panel.tb_open && panel.tb_builder.is_open(), "saving folded the section away");
        // The save re-anchors through the door a pick goes through, so what
        // lands is a reload and a saved theme's own tokens after it.
        assert!(std::mem::take(&mut cx.pending_style_reload), "the save asked for no reload");
        cx.pending_live_edit_request = false;
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.land_the_pending_pins(&mut cx);
        panel.tb_module_rebuilt();
        panel.tb_settle(&mut cx, 2.0);

        // Out of the section, and off to another theme entirely, so that
        // nothing left standing can be mistaken for the saved one.
        panel.toggle_theme_builder(&mut cx);
        cx.pending_style_reload = false;
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.land_the_pending_pins(&mut cx);
        let macos = ThemeChoice::Builtin(ThemePreset::Sheet("macos-dark"));
        let entries = panel.theme_entry_list();
        let index = entries
            .iter()
            .position(|entry| *entry == macos)
            .expect("the picker offers macOS dark");
        panel.apply_theme_choice(&mut cx, index);
        cx.pending_style_reload = false;
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.land_the_pending_pins(&mut cx);
        assert_ne!(theme_tokens_now(&mut cx), built, "the detour changed nothing, so it proves nothing");

        // ...and back to the saved row.
        let entries = panel.theme_entry_list();
        let index = entries
            .iter()
            .position(|entry| matches!(entry, ThemeChoice::Saved(name) if name == "grown"))
            .expect("the picker offers the theme that was saved");
        panel.apply_theme_choice(&mut cx, index);
        cx.pending_style_reload = false;
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        panel.land_the_pending_pins(&mut cx);
        assert_eq!(
            theme_tokens_now(&mut cx),
            built,
            "the theme that was saved is not the theme that came back"
        );
    }

    /// The panel going off is the third door out of a mix, and the widest.
    ///
    /// Shift+F10 over a standing blend used to leave the app wearing it with
    /// every control that could take it off gone from the screen -- no
    /// weights, no reading, no `- mix` -- and the lab still believing it was
    /// installed, so the first module rebuild after that dropped the app to
    /// its bare base theme with nothing left that knew how to put a theme
    /// back.
    ///
    /// Driven through `cancel_interactions`, which is what the panel going
    /// off means: the key route calls it on the press, and the draw that
    /// notices the mode gone calls it however it went -- the bridge's
    /// `/tweak?on=0` included.
    #[test]
    fn the_panel_going_off_hands_the_theme_back() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the mix never reached the app");
        assert!(panel.eq_mix_stands, "the panel does not know the app is wearing a mix");

        panel.cancel_interactions(&mut cx);
        // The reload that carries the theme back, landing: putting a theme
        // back is a choice written onto the Cx and a reload asked for, the
        // same as putting a mix on.
        the_reload_lands(&mut cx, &mut panel, 2.0);

        assert!(!panel.eq_open, "the panel went off with the section still open");
        assert!(!panel.eq_mix_stands, "the panel still believes a mix is standing");
        assert!(!panel.eq_lab.is_open(), "the lab is still open behind a panel that is gone");
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "the panel went off and left the app wearing the mix"
        );
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("omarchy"),
            "the panel went off without putting the sheet back"
        );
    }

    /// The one press in this panel that destroys something somebody made.
    ///
    /// Picking a theme with a mix standing takes the mix off and starts a new
    /// one from the theme picked, so every weight goes to nought -- a minute's
    /// work gone on a press that may only have meant to look at another
    /// theme. Both commands that destroy a FILE ask first, and a file can be
    /// made again; so this asks too, the same way and out of the same field.
    #[test]
    fn a_pick_that_would_throw_a_mix_away_asks_first() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        let blend = theme_color(&mut cx, "color_bg_app");
        let built: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        let preset = panel.theme_preset;

        let entries = panel.theme_entry_list();
        let wanted = ThemeChoice::Builtin(ThemePreset::Sheet("macos-dark"));
        let plain = ThemeChoice::Builtin(ThemePreset::Sheet("macos"));
        let macos = entries
            .iter()
            .position(|entry| *entry == wanted)
            .expect("the picker offers macOS dark");
        let other = entries
            .iter()
            .position(|entry| *entry == plain)
            .expect("the picker offers macOS light");

        // The press asks, and does nothing else whatever.
        panel.apply_theme_choice(&mut cx, macos);
        let now: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_eq!(now, built, "the first press threw the mix away");
        assert_eq!(sheet_in_force(&mut cx), None, "the theme went on before the question was answered");
        assert_eq!(theme_color(&mut cx, "color_bg_app"), blend, "the app stopped wearing the mix");
        assert_eq!(panel.theme_preset, preset, "the picker moved on a press that did nothing");
        assert!(
            panel.theme_msg.contains("mix"),
            "the press was refused without a word about why: {:?}",
            panel.theme_msg
        );

        // A press on ANOTHER row is a new question, never an answer to this
        // one -- which is the whole reason the two questions share a field.
        panel.apply_theme_choice(&mut cx, other);
        let now: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_eq!(now, built, "a press on another row answered the question asked about this one");
        assert_eq!(panel.theme_preset, preset, "a second press on a second row moved the picker");

        // The same press again IS the answer, and then the mix does go: the
        // question is a warning, not a veto.
        panel.apply_theme_choice(&mut cx, other);
        assert_eq!(panel.theme_preset, other, "the answered pick never went on");
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("macos"),
            "the answered pick is not what the app is wearing"
        );
        let after: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_eq!(
            after.iter().filter(|weight| **weight > 0.0).count(),
            1,
            "the answered pick kept the mix it had said it would drop: {after:?}"
        );

        // ...and with nothing left to lose, a pick is one press again.
        panel.eq_settle(&mut cx, 2.0);
        panel.apply_theme_choice(&mut cx, macos);
        assert_eq!(panel.theme_preset, macos, "a pick with no mix standing was made to ask twice");
        assert_eq!(sheet_in_force(&mut cx).as_deref(), Some("macos-dark"));
    }

    /// What a relative column PRINTS adds up to the hundred it is a hundred
    /// parts of.
    ///
    /// The rows hold whole numbers and the arithmetic behind them does not,
    /// so rounding a row at a time put 0 / 37.5 / 37.5 / 25 on screen as
    /// 0 / 38 / 38 / 25 -- a hundred and one parts of a hundred, under a
    /// switch that says the total is held. The rounding is shared out over
    /// the column instead.
    ///
    /// Driven through the panel's own draw of the section, into the real
    /// sliders, off three moves a hand could actually make: the halves come
    /// out of the redistribution, not out of any slider, which is the only
    /// way they can arise at all.
    #[test]
    fn what_a_relative_mix_prints_adds_up_to_a_hundred() {
        use crate::desktop_style::DesktopStyle;
        use crate::makepad_draw::cx_draw::CxDraw;
        use crate::theme_lab::{BlendTheme, RELATIVE_TOTAL};
        const SIZE: Vec2d = Vec2d { x: 320.0, y: 700.0 };
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);

        panel.eq_set_mode(WeightMode::Relative);
        panel.eq_lab.reset();
        let anchor = panel
            .eq_lab
            .index_of(BlendTheme::Sheet("omarchy"))
            .expect("the theme the section was opened on is one of the rows");
        let others: Vec<usize> = (0..panel.eq_lab.rows().len())
            .filter(|index| *index != anchor)
            .take(3)
            .collect();
        assert_eq!(others.len(), 3, "the dark group has fewer rows than this test moves");
        // Two rows taken to half the total each and a third then taking a
        // quarter of what the app is wearing: the quarter comes off the two
        // in proportion, twelve and a half each, and the column is the
        // 0 / 37.5 / 37.5 / 25 that printed as a hundred and one.
        for (index, weight) in others.iter().zip([50.0, 50.0, 25.0]) {
            panel.eq_gesture_ended(*index, weight);
        }
        // Spent before the draw, so that the draw below is the readout and
        // nothing else.
        panel.eq_settle(&mut cx, 1.0);
        let held: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert!(
            held.iter().any(|weight| weight.fract() != 0.0),
            "nothing came out fractional, so this test would pass over any readout at all: {held:?}"
        );

        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        assert!(!head.is_empty(), "the Theme tab has no head to draw the section into");
        {
            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, SIZE);
            let mut draw_list = DrawList2d::new(&mut cx);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            panel.draw_equalizer(&mut cx2d, &head);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        }

        let rows = head.child(live_id!(eq_body)).child(live_id!(eq_rows));
        // The READOUT, which is where a share that is not a row's own value
        // lives: a column rounded over the column is nobody's own number.
        // What each row HOLDS is asserted against the mix underneath it.
        let shown: Vec<f64> = EQ_ROW_IDS[..held.len()]
            .iter()
            .map(|id| rows.child(*id).child(live_id!(eq_weight)).as_fab_slider().readout())
            .collect();
        for (index, value) in shown.iter().enumerate() {
            assert_eq!(
                value.fract(),
                0.0,
                "row {index} prints {value}, which a row of whole numbers cannot print"
            );
            assert!(
                (value - held[index]).abs() < 1.0,
                "row {index} shows {value} where the mix holds {}",
                held[index]
            );
            assert_eq!(
                rows.child(EQ_ROW_IDS[index])
                    .child(live_id!(eq_weight))
                    .as_fab_slider()
                    .value(),
                held[index],
                "row {index} was handed the share it prints as the weight it holds, which is                  where the next arrow key starts from"
            );
        }
        let column: f64 = shown.iter().sum();
        assert_eq!(
            column, RELATIVE_TOTAL,
            "the column reads {column} parts of {RELATIVE_TOTAL}: {shown:?} over {held:?}"
        );
        // ...and the mix itself is untouched by any of it.
        assert_eq!(
            panel.eq_lab.rows().iter().map(|row| row.weight).collect::<Vec<f64>>(),
            held,
            "the readout rounded the arithmetic the blend is made from"
        );
    }

    /// A saved theme with hand edits comes back whole from a mix -- over a
    /// SHEET, which is most of the themes anybody actually picks.
    ///
    /// The pins are emitted at `theme_mod`'s seam, which is where a mix is
    /// emitted and for the same reason: after the themes exist, before a
    /// template bakes `theme.color_x` into a literal. A sheet is not emitted
    /// there. `desktop_style::apply_theme` runs later, in `widgets_mod`, and
    /// its first line points `mod.theme` back at its own base -- straight over
    /// the pins, exactly as it goes over a mix. So writing them onto the Cx
    /// puts a saved theme back whole over a bare base and hands back the
    /// SHEET's own colour over a sheet: the right base, the right sheet, and
    /// none of what the person had chosen.
    ///
    /// `- mix` therefore takes the same road a PICK takes past a sheet --
    /// `pending_theme_script`, landed by `land_the_pending_pins` on the
    /// `Event::LiveEdit` after the reload. The sister test above pins the
    /// bare-base half of this journey, and stands on a bare base on purpose;
    /// this is the half a sheet was quietly eating.
    #[test]
    fn a_sheeted_saved_theme_keeps_its_own_tokens_through_a_mix() {
        use crate::desktop_style::{install, DesktopStyle, StyleSheet};
        use crate::theme_lab::{BlendTheme, RELATIVE_TOTAL};
        // A colour nobody arrives at by accident, so that what is on the app
        // at the end names where it came from.
        const EDITED: u32 = 0x3B_1F_5C_FF;
        const GROUND: &str = "color_bg_app";
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);

        // A sheet on, which is the whole point: it is `apply_theme` running
        // after the seam that used to eat what follows.
        cx.with_vm(|vm| install(vm, StyleSheet::load(DesktopStyle::Omarchy.sheet(false))));
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));
        let sheets_own = theme_color(&mut cx, GROUND).expect("the sheet has a page colour");
        assert!(sheet_in_force(&mut cx).is_some(), "no sheet is on, so this tests the bare case twice");
        assert_ne!(sheets_own, EDITED, "pick a colour the sheet does not already carry");

        // The hand edit, and the theme saved over it -- the sequence the
        // acceptance test is written in.
        let key = LiveId::from_str(GROUND);
        assert!(
            theme_heap_set(&mut cx, key, ScriptValue::from_color(EDITED)),
            "the theme has no {GROUND} to change, so nothing below is pinned"
        );
        assert_eq!(theme_color(&mut cx, GROUND), Some(EDITED));
        panel.theme_name = "violet".to_string();
        panel.save_theme_as(&mut cx);
        assert_eq!(panel.theme_saved(), Some("violet"), "{}", panel.theme_msg);

        // `+ mix`, a weight moved.
        panel.toggle_equalizer(&mut cx);
        assert!(panel.eq_lab.is_open(), "the lab was never entered, so nothing below is tested");
        panel.eq_settle(&mut cx, 0.0);
        let row = panel
            .eq_lab
            .index_of(BlendTheme::Base(crate::theme_tokens::Scheme::Dark))
            .expect("the dark group offers the bare base to mix in");
        panel.eq_set_mode(WeightMode::Absolute);
        panel.eq_gesture_ended(row, RELATIVE_TOTAL);
        panel.eq_settle(&mut cx, 1.0);
        the_reload_lands(&mut cx, &mut panel, 1.0);
        assert_ne!(theme_color(&mut cx, GROUND), Some(EDITED), "the mix never reached the app");

        // ...and `- mix`, which asks for the reload that carries the theme
        // back. The pins ride the tick AFTER it, past the sheet.
        panel.toggle_equalizer(&mut cx);
        assert!(
            panel.pending_theme_script.is_some(),
            "leaving the mix armed no pins, so the sheet below will win by default"
        );
        the_reload_lands(&mut cx, &mut panel, 2.0);
        assert_eq!(
            theme_color(&mut cx, GROUND),
            Some(sheets_own),
            "the sheet did not go back over the pins, so the landing below proves nothing"
        );
        panel.land_the_pending_pins(&mut cx);

        assert_eq!(
            theme_color(&mut cx, GROUND),
            Some(EDITED),
            "`- mix` put back the base and the sheet and threw away every token \r
             the person had actually chosen"
        );
        assert!(sheet_in_force(&mut cx).is_some(), "the sheet went out with the mix");
    }

    /// A theme's name and a theme's pins are one fact, and "save as" used to
    /// move half of it.
    ///
    /// What used to happen, with the mix section FOLDED so that the re-anchor
    /// in `save_theme_as` never ran: the name became the new one and the pins
    /// stayed those of the theme picked before it. From there the picker said
    /// one thing and the panel held another, and the first `- mix` after it
    /// installed the OLD theme's tokens over the screen -- every hand edit
    /// made since gone, under a picker still naming the theme they were saved
    /// into.
    ///
    /// Driven the way it was reported: a saved theme picked, a colour changed
    /// by hand, saved under a second name with the section closed, and then
    /// the section opened, a weight moved and closed again. What comes back
    /// is read off the app.
    #[test]
    fn a_save_as_carries_the_pins_of_what_it_saved() {
        use crate::theme_lab::{BlendTheme, RELATIVE_TOTAL};
        // Two colours nobody arrives at by accident, so that what is on the
        // app at the end names the theme it came from.
        const WAS: u32 = 0xFF_00_00_FF;
        const IS: u32 = 0x00_FF_00_FF;
        const GROUND: &str = "color_bg_app";
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let _store = a_store_of_its_own(&mut panel);
        // Both themes stand on the bare dark base, so that what tells them
        // apart is their PINS and nothing else: a sheet comes back off the vm
        // on its own and would prove nothing about what the panel held.
        cx.with_vm(|vm| crate::desktop_style::uninstall(vm));
        crate::set_base_theme(&mut cx, crate::BaseTheme::Dark);
        cx.with_vm(|vm| vm.with_reload(crate::script_mod));

        // "alpha": the theme in force with one colour changed by hand. The
        // write is what `theme_apply` does for a colour, without the pulse
        // ledger a test has no draw buffers for.
        let key = LiveId::from_str(GROUND);
        assert!(
            theme_heap_set(&mut cx, key, ScriptValue::from_color(WAS)),
            "the theme has no {GROUND} to change, so nothing below is pinned"
        );
        assert_eq!(theme_color(&mut cx, GROUND), Some(WAS));
        panel.theme_name = "alpha".to_string();
        panel.save_theme_as(&mut cx);
        assert_eq!(panel.theme_saved(), Some("alpha"), "{}", panel.theme_msg);

        // Picked off the picker, so that what the panel holds are the pins
        // the STORE handed over and not whatever the save left behind.
        panel.apply_saved_theme(&mut cx, "alpha");
        assert_eq!(panel.theme_saved(), Some("alpha"), "{}", panel.theme_msg);

        // The hand edit, and then "beta" -- with the section FOLDED, which is
        // the case that had nothing to put it right afterwards.
        assert!(theme_heap_set(&mut cx, key, ScriptValue::from_color(IS)));
        assert_eq!(theme_color(&mut cx, GROUND), Some(IS));
        assert!(!panel.eq_open, "the section is open, which is the case already covered");
        panel.theme_name = "beta".to_string();
        panel.save_theme_as(&mut cx);
        assert_eq!(panel.theme_saved(), Some("beta"), "{}", panel.theme_msg);

        // `+ mix`, a weight moved, `- mix`. The one door out of a mix puts
        // back the theme the picker NAMES, pins and all.
        panel.toggle_equalizer(&mut cx);
        assert!(panel.eq_lab.is_open(), "the lab was never entered, so nothing below is tested");
        panel.eq_settle(&mut cx, 0.0);
        let row = panel
            .eq_lab
            .index_of(BlendTheme::Sheet("omarchy"))
            .expect("the dark group offers a sheet to mix in");
        panel.eq_set_mode(WeightMode::Absolute);
        panel.eq_gesture_ended(row, RELATIVE_TOTAL);
        panel.eq_settle(&mut cx, 1.0);
        assert_ne!(theme_color(&mut cx, GROUND), Some(IS), "the mix never reached the app");
        panel.toggle_equalizer(&mut cx);
        // The reload that carries the theme back, landing: putting a theme
        // back is a choice written onto the Cx and a reload asked for, the
        // same as putting a mix on.
        the_reload_lands(&mut cx, &mut panel, 2.0);

        assert_eq!(
            theme_color(&mut cx, GROUND),
            Some(IS),
            "`- mix` put back the pins of the theme picked BEFORE the save, \
             or no pins at all, while the picker went on naming the one written"
        );
        assert_eq!(panel.theme_saved(), Some("beta"), "the picker lost the name it was given");
        assert_eq!(
            sheet_in_force(&mut cx),
            None,
            "a theme saved over a bare base came back wearing the mix's sheet"
        );
    }

    /// The panel going off through the DRAW, which is the bridge's route and
    /// the one route that had no test.
    ///
    /// `cancel_interactions` hands the theme back, and handing it back means
    /// `desktop_style::install`, `vm.with_reload(script_mod)` and a script
    /// reapply: the theme module and the widget module rebuilt. The draw used
    /// to call it from inside its own pass, with a `Cx2d` -- a full module
    /// reload underneath a pass that is drawing from that module, which
    /// happens nowhere else in this library outside tests. The key route
    /// never came this way; `/tweak?on=0` always did.
    ///
    /// So the draw notes the debt and the next event pays it, and this drives
    /// both halves: a real `draw_walk` into a real pass, then a real event.
    #[test]
    fn the_bridge_turning_the_panel_off_hands_the_theme_back() {
        use crate::desktop_style::DesktopStyle;
        use crate::makepad_draw::cx_draw::CxDraw;
        const SIZE: Vec2d = Vec2d { x: 320.0, y: 700.0 };
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the mix never reached the app");

        // The whole of the precondition: the panel was up last frame and the
        // mode has gone off without a key press, which is what `/tweak?on=0`
        // is. The mode is already off in a test process.
        assert!(!tweak_is_on(), "the mode is on, so the draw below takes the other branch");
        panel.was_on = true;

        let rebuilds = panel.eq_lab.rebuilds();
        {
            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, SIZE);
            let mut draw_list = DrawList2d::new(&mut cx);
            // The panel draws into the window's overlay and tears both of its
            // lists down when the mode goes off, so the pass has to have one
            // the way a window's does.
            let overlay = cx.with_vm(crate::makepad_draw::overlay::Overlay::script_new);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            overlay.begin(&mut cx2d);
            let _ = panel.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::default());
            overlay.end(&mut cx2d);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        }

        // Nothing was torn down from inside the pass...
        assert_eq!(
            panel.eq_lab.rebuilds(),
            rebuilds,
            "the draw pass rebuilt the theme module out from under itself"
        );
        assert!(panel.eq_open, "the draw stood the mix down mid-pass");
        assert!(
            panel.stand_down_pending,
            "the draw noticed nothing, so nothing will ever hand the theme back"
        );

        // ...and the first event after it pays.
        panel.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        assert!(!panel.stand_down_pending, "an event went past and the debt is still owed");
        assert!(!panel.eq_open, "the panel is off with the section still open");
        assert!(!panel.eq_lab.is_open(), "the lab is open behind a panel that is gone");
        assert!(!panel.eq_mix_stands, "the panel still believes a mix is standing");
        // The reload that carries the theme back, landing: putting a theme
        // back is a choice written onto the Cx and a reload asked for, the
        // same as putting a mix on.
        the_reload_lands(&mut cx, &mut panel, 2.0);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "the bridge turned the panel off and left the app wearing the mix"
        );
        assert_eq!(
            sheet_in_force(&mut cx).as_deref(),
            Some("omarchy"),
            "the panel went off without putting the sheet back"
        );

        // Once, and not once per event for the rest of the session.
        let rebuilds = panel.eq_lab.rebuilds();
        panel.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        assert_eq!(
            panel.eq_lab.rebuilds(),
            rebuilds,
            "every event after the mode went off rebuilds the module again"
        );
    }

    /// An absolute row is handed the number it prints.
    ///
    /// A row reads `precision: 0`, so what it holds and what it shows are the
    /// same thing only while what it holds is whole. Relative mode was made
    /// to round for the column's sake and absolute mode was left out, one
    /// button away: `set_mode(Absolute)` leaves the weights exactly as it
    /// finds them, halves included, and a row does not quantise what it is
    /// handed. So a row holding 37.5 showed 38, the arrow key took it to 38.5
    /// and it showed 38 again -- a press that moved the mix and moved nothing
    /// anybody could see.
    ///
    /// Driven through the panel's own draw of the section into the real
    /// sliders, off the state the fault is reported from: a relative column
    /// that came down to halves, and then the Absolute button.
    #[test]
    fn an_absolute_row_is_handed_the_number_it_prints() {
        use crate::desktop_style::DesktopStyle;
        use crate::makepad_draw::cx_draw::CxDraw;
        use crate::theme_lab::BlendTheme;
        const SIZE: Vec2d = Vec2d { x: 320.0, y: 700.0 };
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);

        panel.eq_set_mode(WeightMode::Relative);
        panel.eq_lab.reset();
        let anchor = panel
            .eq_lab
            .index_of(BlendTheme::Sheet("omarchy"))
            .expect("the theme the section was opened on is one of the rows");
        let others: Vec<usize> = (0..panel.eq_lab.rows().len())
            .filter(|index| *index != anchor)
            .take(3)
            .collect();
        assert_eq!(others.len(), 3, "the dark group has fewer rows than this test moves");
        // The halves come out of the relative redistribution and out of no
        // slider, which is the only way they arise at all.
        for (index, weight) in others.iter().zip([50.0, 50.0, 25.0]) {
            panel.eq_gesture_ended(*index, weight);
        }
        panel.eq_settle(&mut cx, 1.0);
        // The button. It moves no weight, which is the whole trouble.
        panel.eq_set_mode(WeightMode::Absolute);
        panel.eq_settle(&mut cx, 2.0);
        let held: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert!(
            held.iter().any(|weight| weight.fract() != 0.0),
            "nothing came out fractional, so this test would pass over any readout at all: {held:?}"
        );

        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        assert!(!head.is_empty(), "the Theme tab has no head to draw the section into");
        let draw_the_section = |cx: &mut Cx, panel: &mut Tweaker| -> Vec<f64> {
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut draw_list = DrawList2d::new(cx);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            panel.draw_equalizer(&mut cx2d, &head);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
            let rows = head.child(live_id!(eq_body)).child(live_id!(eq_rows));
            EQ_ROW_IDS[..held.len()]
                .iter()
                .map(|id| rows.child(*id).child(live_id!(eq_weight)).as_fab_slider().readout())
                .collect()
        };

        let shown = draw_the_section(&mut cx, &mut panel);
        for (index, value) in shown.iter().enumerate() {
            // Whole is the whole of it: at `precision: 0` a whole number is
            // the one case where what the row holds and what it prints are
            // the same, and what it holds is what the next arrow steps from.
            assert_eq!(
                value.fract(),
                0.0,
                "row {index} was handed {value}, which a row of whole numbers cannot print"
            );
        }
        // ...and one step from there moves the number on the screen. An
        // arrow starts from what the row HOLDS -- the half included, which is
        // the whole point of the two numbers being separate -- so this is
        // that press reported back the way a FabSlider reports it.
        let moved = held
            .iter()
            .position(|weight| weight.fract() != 0.0)
            .expect("a fractional row, asserted above");
        panel.eq_gesture_ended(moved, held[moved] + 1.0);
        panel.eq_settle(&mut cx, 3.0);
        let after = draw_the_section(&mut cx, &mut panel);
        assert_eq!(
            after[moved],
            shown[moved] + 1.0,
            "one arrow press moved the mix and left the row reading {}",
            shown[moved]
        );
        // And the blend is still made from the halves it was made from.
        assert_eq!(
            panel.eq_lab.rows()[anchor].weight,
            held[anchor],
            "the readout rounded the arithmetic the blend is made from"
        );
    }

    /// A row that is in the mix never prints the panel's own word for out of
    /// it.
    ///
    /// Clicking a theme's name sets its weight to nought and that is the
    /// documented way to take a theme out, so 0 on a row means "not in this
    /// mix". The column's rounding floored every row first, so eight rows at
    /// four tenths of a part under an anchor holding almost the whole hundred
    /// came out as some 1s and some 0s -- and the 0s went on contributing
    /// four tenths each. A row saying it is out while moving the blend is the
    /// panel contradicting itself in its own vocabulary, and it is what the
    /// surprise leaves whenever its bell curve has a tail, which is most
    /// times it is pressed.
    ///
    /// The tail is built here by hand rather than hunted for in a seed, so
    /// that the test names the numbers it is about. Driven through the
    /// panel's own draw of the section into the real sliders.
    #[test]
    fn a_row_in_the_mix_never_prints_as_out_of_it() {
        use crate::desktop_style::DesktopStyle;
        use crate::makepad_draw::cx_draw::CxDraw;
        use crate::theme_lab::{BlendTheme, RELATIVE_TOTAL};
        const SIZE: Vec2d = Vec2d { x: 320.0, y: 700.0 };
        const TAIL: f64 = 0.4;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let anchor = panel
            .eq_lab
            .index_of(BlendTheme::Sheet("omarchy"))
            .expect("the theme the section was opened on is one of the rows");
        let count = panel.eq_lab.rows().len();
        assert!(count >= 4, "the dark group is too short to have a tail at all");

        // Absolute, because that is the mode a weight can be stated in;
        // relative, because the column that prints is the relative one. The
        // weights add to the total already, so going relative is a scale by
        // one and the numbers below are the numbers on the rows.
        panel.eq_set_mode(WeightMode::Absolute);
        for index in 0..count {
            let weight = if index == anchor {
                RELATIVE_TOTAL - TAIL * (count - 1) as f64
            } else {
                TAIL
            };
            panel.eq_weight_moved(index, weight);
        }
        panel.eq_set_mode(WeightMode::Relative);
        panel.eq_settle(&mut cx, 1.0);
        let held: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        let tail = held.iter().filter(|weight| **weight > 0.0 && **weight < 0.5).count();
        assert!(
            tail >= 2,
            "no row came out under half a part, so this test would pass over any rounding at \
             all: {held:?}"
        );

        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        assert!(!head.is_empty(), "the Theme tab has no head to draw the section into");
        {
            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, SIZE);
            let mut draw_list = DrawList2d::new(&mut cx);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            panel.draw_equalizer(&mut cx2d, &head);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        }

        let rows = head.child(live_id!(eq_body)).child(live_id!(eq_rows));
        let shown: Vec<f64> = EQ_ROW_IDS[..held.len()]
            .iter()
            .map(|id| rows.child(*id).child(live_id!(eq_weight)).as_fab_slider().readout())
            .collect();
        for (index, value) in shown.iter().enumerate() {
            assert_eq!(value.fract(), 0.0, "row {index} prints {value}");
            if held[index] > 0.0 {
                assert!(
                    *value >= 1.0,
                    "row {index} holds {} of the blend and prints {value}, which is this \
                     panel's word for out of the mix",
                    held[index]
                );
            } else {
                assert_eq!(
                    *value, 0.0,
                    "row {index} is out of the mix and the column says it is in it"
                );
            }
        }
        // ...and the column still adds to the hundred it is a hundred parts
        // of, which is what the lifting is taken out of.
        let column: f64 = shown.iter().sum();
        assert_eq!(
            column, RELATIVE_TOTAL,
            "the column reads {column} parts of {RELATIVE_TOTAL}: {shown:?} over {held:?}"
        );
        // And the mix itself is untouched by any of it.
        assert_eq!(
            panel.eq_lab.rows().iter().map(|row| row.weight).collect::<Vec<f64>>(),
            held,
            "the readout rounded the arithmetic the blend is made from"
        );
    }

    /// The Right arrow on the biggest row of a mix moves that theme UP.
    ///
    /// Five clicks from opening the panel -- `+ mix`, `relative`, the
    /// surprise, a press on the biggest row's track -- and the key the hand
    /// reaches for first walked that row DOWN. A relative column shares its
    /// rounding out over the column and takes the leftover parts off the
    /// largest share, so the dominant row PRINTS several below what it
    /// HOLDS. The panel wrote that printed number into the row, the row
    /// stepped from it, and Right asked for four parts less than the row
    /// already had -- every press of the key that means more taking a piece
    /// of the biggest theme in the mix, and paying for a module rebuild to
    /// do it. Where the gap was narrower than one step the row could not
    /// move at all, for ever.
    ///
    /// Driven the whole way down: the panel's own draw into the real rows, a
    /// real key event to the row the keyboard is on, the action it sends
    /// routed back through the panel's own handler, and the mix read off the
    /// lab afterwards.
    #[test]
    fn the_right_arrow_on_the_biggest_share_moves_the_mix_up() {
        use crate::desktop_style::DesktopStyle;
        use crate::makepad_draw::cx_draw::CxDraw;
        use crate::theme_lab::BlendTheme;
        use std::cell::Cell;
        const SIZE: Vec2d = Vec2d { x: 320.0, y: 700.0 };
        const WINDOW: WindowId = WindowId(1, 1);
        // A seed whose bell curve has a tail, which is most of them. What
        // the column has to look like for this test to be about anything is
        // asserted below rather than trusted to the draw.
        const SEED: u64 = 3;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        assert!(
            panel
                .eq_lab
                .index_of(BlendTheme::Sheet("omarchy"))
                .is_some(),
            "the theme the section was opened on is not one of the rows"
        );
        panel.eq_set_mode(WeightMode::Relative);
        // What the surprise draws. Taken from the lab rather than through
        // `eq_surprise`, which walks its own seed on every press: the mix
        // wanted here is one with a tail, and not one particular press.
        panel.eq_lab.randomize(SEED);
        panel.eq_mix_changed();
        panel.eq_settle(&mut cx, 1.0);
        let held: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        let top = (0..held.len())
            .max_by(|a, b| held[*a].total_cmp(&held[*b]))
            .expect("the mix has rows");

        panel.ensure_sidebar(&mut cx);
        let sidebar = panel.sidebar.clone().expect("the panel built a sidebar");
        let head = sidebar.child(live_id!(theme_head));
        assert!(!head.is_empty(), "the Theme tab has no head to draw the section into");
        // The head is hidden until the Theme tab is the one on show, and the
        // sidebar is what normally shows it. Nothing here drives the tabs,
        // and a row that was never laid out has nowhere for a press to land.
        head.set_visible(&mut cx, true);
        let draw_the_section = |cx: &mut Cx, panel: &mut Tweaker| {
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut draw_list = DrawList2d::new(cx);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            panel.draw_equalizer(&mut cx2d, &head);
            // ...and the rows are DRAWN, because the section's own pass only
            // fills them in: a press needs a row that has been put somewhere,
            // and the sidebar is what normally puts it there.
            head.draw_all(&mut cx2d, &mut Scope::empty());
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        };
        draw_the_section(&mut cx, &mut panel);
        let rows = head.child(live_id!(eq_body)).child(live_id!(eq_rows));
        let row = rows.child(EQ_ROW_IDS[top]).child(live_id!(eq_weight));
        let biggest = row.as_fab_slider();
        assert_eq!(
            biggest.value(),
            held[top],
            "the biggest row stands for {} of the blend and was handed {}",
            held[top],
            biggest.value()
        );
        let printed = biggest.readout();
        assert!(
            printed <= held[top] - 2.0,
            "the biggest row prints {printed} of a held {}, so there is no gap here for an \
             arrow to fall into and this test would pass over the fault it is about",
            held[top]
        );

        // The keyboard, taken the way a hand has to take it: there is no tab
        // order into the mix, so the door in is a press on the row -- which
        // is the gesture the fault was reported on. It moves the row it
        // lands on, and the panel is never told: the mix is put back below
        // and drawn again, which is what returns the row to the mix's own
        // numbers. Dispatched rather than captured, because the focus moves
        // on the cycle that runs once the press's actions have gone out.
        let face = row.area().rect(&cx);
        assert!(face.size.x > 0.0, "the row was never drawn, so the press lands nowhere");
        let at = face.pos + face.size * 0.5;
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        let down = Event::MouseDown(MouseDownEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 1.0,
        });
        row.handle_event(&mut cx, &down, &mut Scope::empty());
        cx.handle_actions();
        let up = Event::MouseUp(MouseUpEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 1.1,
        });
        row.handle_event(&mut cx, &up, &mut Scope::empty());
        cx.handle_actions();
        cx.fingers.first_mouse_button = None;
        assert!(
            cx.has_key_focus(row.area()),
            "the press left the keyboard elsewhere, so the arrows below reach nothing"
        );
        panel.eq_lab.randomize(SEED);
        panel.eq_mix_changed();
        panel.eq_settle(&mut cx, 2.0);
        draw_the_section(&mut cx, &mut panel);
        assert_eq!(biggest.value(), held[top], "the column is not the one the presses are about");

        // ...and then the key. Four of them, because one press moving the
        // right way is not the whole of it: the row that could not move at
        // all moved by nothing four times running, and each of those presses
        // cost an install.
        let mut printing = printed;
        for press in 0..4 {
            let standing = panel.eq_lab.rows()[top].weight;
            let arrow = Event::KeyDown(KeyEvent {
                key_code: KeyCode::ArrowRight,
                is_repeat: false,
                modifiers: KeyModifiers::default(),
                time: 2.0 + press as f64,
            });
            let actions = cx.capture_actions(|cx| {
                row.handle_event(cx, &arrow, &mut Scope::empty());
            });
            let asked = biggest
                .changed(&actions)
                .expect("press {press}: the arrow moved nothing at all");
            assert!(
                asked > standing,
                "press {press}: Right asked for {asked} on a row already holding {standing}"
            );
            // Through the panel's own routing, which is what turns a row's
            // action into a weight in the lab.
            panel.handle_sidebar_actions(&mut cx, &actions);
            panel.eq_settle(&mut cx, 3.0 + press as f64);
            let now = panel.eq_lab.rows()[top].weight;
            assert!(
                now > standing,
                "press {press}: the key that means more took the mix from {standing} to {now}"
            );
            draw_the_section(&mut cx, &mut panel);
            let shows = biggest.readout();
            assert!(
                shows >= printing,
                "press {press}: the number on the screen went from {printing} to {shows}"
            );
            printing = shows;
            // ...and the column is still a hundred parts of a hundred.
            let column: f64 = (0..held.len())
                .map(|index| {
                    rows.child(EQ_ROW_IDS[index])
                        .child(live_id!(eq_weight))
                        .as_fab_slider()
                        .readout()
                })
                .sum();
            assert_eq!(column, RELATIVE_TOTAL, "press {press}: the column reads {column} parts");
        }
        assert!(
            printing > printed,
            "four presses of the key that means more left the row reading {printed} still"
        );
    }

    /// A mix with nothing in it is not a mix, and the panel says so.
    ///
    /// Clicking every row's name in turn takes every theme out, and a blend
    /// of nothing refuses itself. The refusal used to be dropped on the
    /// floor: the flag that says an install is owed was cleared BEFORE the
    /// install was tried, so the move went nowhere, no frame was asked for,
    /// and the app went on wearing the blend from before with the panel
    /// showing an empty column. Nothing short of moving a weight got out of
    /// it. An empty column has one reading a person can act on -- the theme
    /// the section was opened on -- so that is what goes back.
    #[test]
    fn a_mix_with_nothing_left_in_it_puts_the_entry_theme_back() {
        use crate::desktop_style::DesktopStyle;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the mix never reached the app");
        assert!(panel.eq_mix_stands, "the panel does not know the app is wearing a mix");

        // Every theme out, which is a click on every name.
        for index in 0..panel.eq_lab.rows().len() {
            panel.eq_row_cleared(index);
        }
        assert!(panel.eq_apply_due, "taking every theme out asked the panel for nothing");
        assert!(
            panel.eq_settle(&mut cx, 2.0),
            "the refused install was dropped, and nothing will ever ask for it again"
        );
        let weights: Vec<f64> = panel.eq_lab.rows().iter().map(|row| row.weight).collect();
        assert_eq!(
            weights.iter().filter(|weight| **weight > 0.0).count(),
            1,
            "an empty column was left empty, with the app wearing a blend nobody can reach: \
             {weights:?}"
        );

        // ...and the frame that was asked for pays it.
        panel.eq_settle(&mut cx, 3.0);
        assert!(!panel.eq_apply_due, "the mix is still waiting on an install nobody will ask for");
        assert!(!panel.eq_mix_stands, "the panel still believes a mix is standing over the app");
        // The reload that carries the theme back, landing: putting a theme
        // back is a choice written onto the Cx and a reload asked for, the
        // same as putting a mix on.
        the_reload_lands(&mut cx, &mut panel, 4.0);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "the app is still wearing the blend of a mix with nothing in it"
        );
    }

    /// A panel that has already stood down does not queue a second one.
    ///
    /// Shift+F10 stands the panel down on the PRESS, with a `Cx` of its own.
    /// The draw that follows it found the mode off and the panel up last
    /// frame and asked for the whole of it again -- a second theme handed
    /// back, and a frame asked for to do it on, every time the mode goes off
    /// by the key. The draw's debt belongs to the routes that cannot stand
    /// down where they notice, the bridge's `/tweak?on=0` first among them.
    #[test]
    fn a_panel_already_stood_down_does_not_queue_another() {
        use crate::desktop_style::DesktopStyle;
        use crate::makepad_draw::cx_draw::CxDraw;
        const SIZE: Vec2d = Vec2d { x: 320.0, y: 700.0 };
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        open_the_mix_on(&mut cx, &mut panel, DesktopStyle::Omarchy);
        let entry = theme_color(&mut cx, "color_bg_app");
        mix_in_the_dark_base(&mut cx, &mut panel, 1.0);
        assert_ne!(theme_color(&mut cx, "color_bg_app"), entry, "the mix never reached the app");

        // The panel was up last frame and the key has just turned the mode
        // off, which is the press standing it down. The mode is already off
        // in a test process.
        assert!(!tweak_is_on(), "the mode is on, so the draw below takes the other branch");
        panel.was_on = true;
        panel.cancel_interactions(&mut cx);
        assert!(!panel.eq_open, "the press left the section open");
        // The reload that carries the theme back, landing: putting a theme
        // back is a choice written onto the Cx and a reload asked for, the
        // same as putting a mix on.
        the_reload_lands(&mut cx, &mut panel, 2.0);
        assert_eq!(
            theme_color(&mut cx, "color_bg_app"),
            entry,
            "the press went past without handing the theme back, so there is nothing here to \
             ask about doing twice"
        );

        let frame = panel.next_frame;
        {
            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, SIZE);
            let mut draw_list = DrawList2d::new(&mut cx);
            // The panel draws into the window's overlay and tears both of its
            // lists down when the mode goes off, so the pass has to have one
            // the way a window's does.
            let overlay = cx.with_vm(crate::makepad_draw::overlay::Overlay::script_new);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            overlay.begin(&mut cx2d);
            let _ = panel.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::default());
            overlay.end(&mut cx2d);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        }
        assert!(
            !panel.stand_down_pending,
            "the draw queued a stand-down for a panel that has already stood down"
        );
        assert_eq!(
            panel.next_frame, frame,
            "and asked for a frame to pay a debt nobody owes"
        );
    }

    /// The colour count's rung for `count`, as the panel addresses it.
    fn the_count_rung(head: &WidgetRef, count: usize) -> WidgetRef {
        head.child(live_id!(tb_body)).child(live_id!(tb_count_row)).child(TB_COUNT_IDS[count - 1])
    }

    /// A press on the colour count's rung for `count`, and the head drawn
    /// again with whatever it installed landed.
    fn a_count_pressed(cx: &mut Cx, panel: &mut Tweaker, head: &WidgetRef, count: usize, now: f64) {
        let rung = the_count_rung(head, count);
        one_press_on(cx, panel, head, &rung);
        the_palette_lands(cx, panel, now);
        draw_the_theme_head(cx, panel, head);
    }

    fn the_row(head: &WidgetRef, which: BuildRow) -> WidgetRef {
        head.child(live_id!(tb_body)).child(live_id!(tb_rows)).child(which.line()).child(which.slot())
    }

    /// The count is a row of four rungs on a line of its own over the seed
    /// row, named "Colours", left-aligned, and it opens on four. It fits the
    /// default sidebar and moves nothing on the row under it.
    #[test]
    fn the_colour_count_is_four_rungs_over_the_seed_row_and_opens_on_four() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = the_builder_drawn(&mut cx, &mut panel);
        let width = DEFAULT_SIDEBAR_WIDTH - 8.0;
        draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
        draw_the_theme_head_at(&mut cx, &mut panel, &head, width);
        assert_eq!(panel.tb_builder.params().color_count, 4);
        let body = head.child(live_id!(tb_body));
        let row = body.child(live_id!(tb_count_row)).area().rect(&cx);
        let seeds = body.child(live_id!(tb_seed_row)).area().rect(&cx);
        assert!(row.size.y > 0.0 && row.pos.y + row.size.y <= seeds.pos.y + 0.5, "the count is not over the seed row: {row:?} {seeds:?}");
        assert_eq!(body.child(live_id!(tb_count_row)).child(live_id!(tb_count_name)).text(), "Colours");
        let mut right = row.pos.x;
        for count in COLOR_COUNTS {
            let rung = the_count_rung(&head, count);
            let face = rung.area().rect(&cx);
            assert!(face.size.x > 0.0, "the rung for {count} never drew");
            assert!(face.pos.x >= right - 0.5, "the rungs are out of order");
            right = face.pos.x + face.size.x;
            assert_eq!(rung.text(), count.to_string());
            assert_eq!(panel.tb_count_uids[count - 1], rung.widget_uid().0, "the rung for {count} is routed by another uid");
        }
        assert!(right <= seeds.pos.x + seeds.size.x + 0.5, "the rungs run off the sidebar at its default width");
        // Left-aligned: the row starts where the seed row does, and its
        // rungs are near that edge rather than pushed off to the far one.
        assert!((row.pos.x - seeds.pos.x).abs() < 0.5, "the count row does not start where the seed row does");
        let first = the_count_rung(&head, 1).area().rect(&cx);
        assert!(first.pos.x - row.pos.x < 60.0, "the rungs are not at the row's left: {first:?} in {row:?}");
    }

    /// One colour: only the primary's square, the Saturation row greyed and
    /// deaf to a press on it, the Lightness row moving a page that stays
    /// grey, and the saturation that was set back in force at four.
    ///
    /// Seen failing with the row left on at one, where the press on its
    /// name put the saturation back to its top under a page it cannot
    /// colour.
    #[test]
    fn one_colour_greys_the_saturation_row_and_hands_its_value_back_at_four() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        panel.tb_gesture_ended(BuildRow::Saturation, 30.0);
        the_palette_lands(&mut cx, &mut panel, 1.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        let four = panel.tb_builder.params();
        assert!((four.saturation - 0.3).abs() < 1e-9);

        a_count_pressed(&mut cx, &mut panel, &head, 1, 2.0);
        let one = panel.tb_builder.params();
        assert_eq!(one.color_count, 1, "the rung did not set the count");
        let seed_row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
        for (which, id) in TB_COLOR_IDS.iter().enumerate() {
            let square = seed_row.child(*id).child(live_id!(tb_color)).area().rect(&cx);
            assert_eq!(square.size.x > 0.0, which == 0, "square {which} at one colour: {square:?}");
            assert_eq!(panel.tb_color_uids[which] != 0, which == 0, "square {which} is routed at one colour");
        }
        let saturation = the_row(&head, BuildRow::Saturation);
        assert!(!saturation.as_fab_slider().enabled(), "the Saturation row is on at one colour");
        assert!(the_row(&head, BuildRow::Lightness).as_fab_slider().enabled());
        // A press on its name is the row's reset, and it answers nothing.
        let face = saturation.area().rect(&cx);
        one_press_at(&mut cx, &mut panel, &head, face.pos + dvec2(8.0, face.size.y * 0.5));
        let uid = saturation.widget_uid();
        let actions = cx.capture_actions(|cx| {
            cx.widget_action(uid, FabSliderAction::Changed(90.0));
            cx.widget_action(uid, FabSliderAction::Reset);
        });
        panel.handle_sidebar_actions(&mut cx, &actions);
        assert!((panel.tb_builder.params().saturation - 0.3).abs() < 1e-9, "the greyed row moved the saturation");

        // The lightness still carries the page, and it stays a grey.
        let page = |panel: &Tweaker| panel.tb_builder.built().and_then(|built| built.color("color_bg_app")).expect("a page");
        let before = page(&panel);
        let dark = one.dark();
        panel.tb_gesture_ended(BuildRow::Lightness, if dark { 10.0 } else { 95.0 });
        let after = page(&panel);
        assert_ne!(before, after, "the lightness did not move the page at one colour");
        for rgba in [before, after] {
            assert!(rgba >> 24 == (rgba >> 16) & 0xFF && (rgba >> 16) & 0xFF == (rgba >> 8) & 0xFF, "the page at one colour is {rgba:08X}");
        }

        the_palette_lands(&mut cx, &mut panel, 3.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        a_count_pressed(&mut cx, &mut panel, &head, 4, 4.0);
        let back = panel.tb_builder.params();
        assert!(the_row(&head, BuildRow::Saturation).as_fab_slider().enabled(), "the Saturation row stayed off at four");
        assert!((back.saturation - 0.3).abs() < 1e-9, "the saturation did not come back");
        assert_eq!(back.palette(), four.palette(), "the four colours did not come back");
    }

    /// A seed on a slot the count comes down past moves to the primary, and
    /// the header follows it there. There is no picker to list the slots any
    /// more: the squares themselves say which one the chips follow.
    #[test]
    fn a_count_that_hides_the_seeds_slot_puts_it_on_the_primary() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        a_square_touched(&mut cx, &mut panel, &head, 2);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Tertiary);
        a_count_pressed(&mut cx, &mut panel, &head, 3, 1.0);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Primary, "the seed stayed on a slot the count derives");
        assert_eq!(header_inks(&cx, &head), [true, false, false, false]);
        // The surface is chosen at two, so a seed on it survives the way
        // down; the secondary is not, and does not.
        a_count_pressed(&mut cx, &mut panel, &head, 4, 2.0);
        a_square_touched(&mut cx, &mut panel, &head, 3);
        a_count_pressed(&mut cx, &mut panel, &head, 2, 3.0);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Surface, "a slot the count still chooses lost the seed");
        assert_eq!(header_inks(&cx, &head), [false, false, false, true]);
        a_square_touched(&mut cx, &mut panel, &head, 0);
        a_count_pressed(&mut cx, &mut panel, &head, 4, 4.0);
        a_square_touched(&mut cx, &mut panel, &head, 1);
        a_count_pressed(&mut cx, &mut panel, &head, 2, 5.0);
        assert_eq!(panel.tb_seed_slot, SeedSlot::Primary);
    }

    /// A count grows the carousel again, as the engine grows it for that
    /// count, in chips of as many squares -- the chip and the row as tall as
    /// the colours shown -- and outlines the chip that is the palette in
    /// force if the row offers one. What a count hides comes back when it
    /// goes up, through an edit and a chip at the lower count both.
    ///
    /// Seen failing with an edit naming the four in force, where the colours
    /// a lower count derived overwrote the ones it had hidden.
    #[test]
    fn a_count_regrows_the_carousel_and_what_it_hides_comes_back() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        let mine = panel.tb_builder.params().palette();
        let rebuilt = panel.tb_builder.rebuilds();
        let mut now = 10.0;
        for count in [3, 2, 1, 4] {
            now += 1.0;
            a_count_pressed(&mut cx, &mut panel, &head, count, now);
            let params = panel.tb_builder.params();
            assert_eq!(params.color_count, count);
            // One colour has no row at all -- there is nothing to suggest, and
            // the chips would be the square above them over and over: see
            // `one_colour_hides_the_carousel_and_the_seed_picker_with_it`.
            // What it hides still has to come back, which is the rest of this.
            if count == 1 {
                assert!(panel.tb_suggestions.is_empty(), "one colour grew a row");
                assert_eq!(the_carousel(&head).area().rect(&cx).size.y, 0.0, "one colour drew a row");
                continue;
            }
            let want = all_suggestions_for(count, SeedSlot::Primary, params.favourite, params.dark(), &panel.tb_own_schemes, Schemes::RoundThePick);
            assert_eq!(panel.tb_suggestions, want, "{count}: the carousel is not the row for {count} colours");
            let carousel = the_carousel(&head);
            let row = carousel.borrow::<FabPaletteCarousel>().expect("a carousel");
            assert_eq!(row.bands(), count, "{count}: the chips show another number of squares");
            let chip = row.chip_rect(&cx, 0).expect("a first chip");
            assert!((chip.size.y - 22.0 * count as f64).abs() < 0.5, "{count}: a chip is {} tall", chip.size.y);
            assert!((carousel.area().rect(&cx).size.y - 22.0 * count as f64).abs() < 0.5, "{count}: the row keeps room it does not show");
            for (at, offer) in want.iter().enumerate().take(6) {
                let bands = row.chip_colors(at).expect("a chip");
                for (band, colour) in offer.shown().iter().enumerate() {
                    assert_eq!(bands[band], band_of(*colour), "{count}: chip {at} band {band}");
                }
            }
            drop(row);
            let worn = want.iter().position(|offer| offer.worn_by(&params));
            assert_eq!(panel.tb_chosen_index(), worn, "{count}: the chip in force is not the one outlined");
        }
        assert!(panel.tb_builder.rebuilds() > rebuilt, "a count installed nothing");
        assert_eq!(panel.tb_builder.params().palette(), mine, "four again is not the palette four had");

        // An edit at two, and a chip at two: the secondary and the tertiary
        // two hid are there again at four.
        a_count_pressed(&mut cx, &mut panel, &head, 2, 20.0);
        let edited = crate::theme_tokens::hsl_to_rgb(160.0, 0.6, 0.5);
        panel.tb_color_ended(0, edited);
        panel.tb_color_ended(3, crate::theme_tokens::hsl_to_rgb(250.0, 0.4, 0.3));
        the_palette_lands(&mut cx, &mut panel, 21.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        // Read before the install lands: a four that came back as the steps
        // two derived would be the theme two already had, and install nothing.
        one_press_on(&mut cx, &mut panel, &head, &the_count_rung(&head, 4));
        let back = panel.tb_builder.params().palette();
        assert_eq!(back[0], edited | 0xFF);
        assert_eq!([back[1], back[2]], [mine[1] | 0xFF, mine[2] | 0xFF], "the colours two hid were lost to an edit");
        the_palette_lands(&mut cx, &mut panel, 22.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        a_count_pressed(&mut cx, &mut panel, &head, 2, 23.0);
        panel.tb_chip_pressed(3);
        the_palette_lands(&mut cx, &mut panel, 24.0);
        draw_the_theme_head(&mut cx, &mut panel, &head);
        assert!(panel.tb_chosen_index().is_some(), "the chip pressed at two is not outlined");
        a_count_pressed(&mut cx, &mut panel, &head, 4, 25.0);
        let back = panel.tb_builder.params().palette();
        assert_eq!([back[1], back[2]], [mine[1] | 0xFF, mine[2] | 0xFF], "the colours two hid were lost to a chip");
    }

    fn band_of(packed: u32) -> Vec4f {
        let rgba = rgba_of(packed);
        vec4(rgba[0], rgba[1], rgba[2], rgba[3])
    }

    /// A drag works over the squares a count shows and nowhere else: at two
    /// the primary and the surface trade, the drop zones are the two squares
    /// and the three gaps round them, and the colours two hides stay where
    /// they are.
    #[test]
    fn a_colour_is_carried_among_the_squares_shown_only() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let widget = bare_panel(&mut cx);
        let mut panel = widget.borrow_mut::<Tweaker>().expect("a Tweaker");
        let head = a_builder_with_a_palette_on(&mut cx, &mut panel);
        a_count_pressed(&mut cx, &mut panel, &head, 2, 1.0);
        let was = panel.tb_builder.params().chosen_palette();
        let seed_row = head.child(live_id!(tb_body)).child(live_id!(tb_seed_row));
        let square = |slot: usize| seed_row.child(TB_COLOR_IDS[slot]).child(live_id!(tb_color)).area().rect(&cx);
        let (prim, surf) = (square(0), square(3));
        assert!(prim.size.x > 0.0 && surf.size.x > 0.0 && square(1).size.x == 0.0 && square(2).size.x == 0.0);
        // The two share the row the four had.
        assert!(prim.size.x > 40.0, "the two squares did not take the row: {prim:?}");
        let middle = |rect: Rect| rect.pos + rect.size * 0.5;
        assert_eq!(panel.tb_drop_at(&cx, 0, middle(surf)), Some(TbDrop::Swap(1)), "the surface is not a place to drop the primary");
        assert_eq!(panel.tb_drop_at(&cx, 3, middle(prim)), Some(TbDrop::Swap(0)));
        assert_eq!(panel.tb_drop_at(&cx, 0, dvec2(surf.pos.x + surf.size.x - 2.0, middle(surf).y)), Some(TbDrop::Insert(2)));
        assert_eq!(panel.tb_drop_at(&cx, 1, middle(surf)), None, "a hidden square was carried");
        panel.tb_mark_drop(&mut cx, Some(TbDrop::Swap(1)));
        assert_eq!(panel.tb_color_target, Some(3), "the lit square is not the surface");
        panel.tb_mark_drop(&mut cx, None);
        panel.tb_colors_dropped(0, TbDrop::Swap(1));
        let now = panel.tb_builder.params().chosen_palette();
        assert_eq!(now, [was[3], was[1], was[2], was[0]], "the trade at two moved a hidden colour");
        panel.tb_colors_dropped(3, TbDrop::Insert(0));
        assert_eq!(panel.tb_builder.params().chosen_palette(), was, "the move at two did not put the two back");
        panel.tb_colors_dropped(1, TbDrop::Swap(0));
        assert_eq!(panel.tb_builder.params().chosen_palette(), was, "a hidden square was dropped");
        // The zones over two squares, on their own.
        let two = [Rect { pos: dvec2(0.0, 10.0), size: dvec2(50.0, 16.0) }, Rect { pos: dvec2(53.0, 10.0), size: dvec2(50.0, 16.0) }];
        assert_eq!(tb_drop_zone(&two, 0.0, 200.0, 0, dvec2(78.0, 18.0)), Some(TbDrop::Swap(1)));
        assert_eq!(tb_drop_zone(&two, 0.0, 200.0, 0, dvec2(101.0, 18.0)), Some(TbDrop::Insert(2)));
        assert_eq!(tb_drop_zone(&two, 0.0, 200.0, 1, dvec2(2.0, 18.0)), Some(TbDrop::Insert(0)));
        assert_eq!(tb_drop_zone(&two, 0.0, 200.0, 0, dvec2(51.5, 18.0)), None, "the gap beside the carried square is a drop");
        let bar = tb_insert_bar(&two, 2);
        assert!(bar.pos.x > 103.0, "the bar after the last of two stands at {bar:?}");
        // And one square is no row to carry a colour along.
        assert_eq!(tb_dropped_among(was, &[0], 0, TbDrop::Insert(1)), was);
    }
