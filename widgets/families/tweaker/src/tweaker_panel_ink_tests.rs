    use crate::desktop_style::{catalogue, install, uninstall, StyleSheet};
    use crate::makepad_draw::*;
    use crate::theme_tokens::{reads_on, LEGIBLE};

    /// One entry of a runtime table, as the VM has it right now.
    fn table_color(cx: &mut Cx, table: LiveId, key: &str) -> u32 {
        cx.with_vm(|vm| {
            let module = vm.module(table);
            vm.value(module, LiveId::from_str(key))
                .as_color()
                .unwrap_or_else(|| panic!("`{key}` is not a colour in this table"))
        })
    }

    /// The panel's own ink grades sit on the fab palette's grounds, and read
    /// on them under every sheet. The palette's own pairs are read beside
    /// the palette, in `fab_controls`; these two grades are this table's.
    #[test]
    fn the_panels_own_inks_read_on_its_grounds_under_every_sheet() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        cx.with_vm(crate::script_mod);
        for entry in [None].into_iter().chain(catalogue().into_iter().map(Some)) {
            cx.with_vm(|vm| {
                match entry {
                    Some(entry) => install(vm, StyleSheet::load(entry)),
                    None => uninstall(vm),
                }
                vm.with_reload(crate::script_mod);
            });
            let where_ = entry.map(|entry| entry.id).unwrap_or("no sheet");
            for (ground, ink) in [("color_area", "text_dim"), ("color_input", "text_muted")] {
                let g = table_color(&mut cx, id!(fab), ground);
                let i = table_color(&mut cx, id!(tweak_panel), ink);
                let apart = reads_on(g, i);
                assert!(apart >= LEGIBLE, "{where_}: panel `{ink}` on `{ground}` is {apart:.2}");
            }
        }
    }
