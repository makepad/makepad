//! Extra widget style sheets, `themes/<id>/{theme,widgets}.splash`. They lay
//! out as tiles (the Omarchy family). The first eleven name their fonts from
//! the widget library's resources only, so their `crate_resource("self:...")`
//! resolves against `makepad_widgets_core::widgets_dir`; the others also name
//! fonts this crate ships (`self:resources/...`, the fonts in `resources/`,
//! each next to its licence), resolved against `sheets_dir`.
use makepad_widgets_core::desktop_style::{self, DesktopStyle, SheetEntry};
use makepad_widgets_core::sheet_entry;

pub mod blob;
pub mod cap;

/// This crate's directory: a sheet's `self:` names files under it, so
/// `crate_resource("self:resources/Fredoka-Variable.ttf")` is a font this
/// crate ships.
pub fn sheets_dir() -> &'static str {
    env!("CARGO_MANIFEST_DIR").trim_start_matches(r"\\?\")
}

macro_rules! sheet {
    ($id:literal, $label:literal) => {
        sheet_entry!(
            dir: "themes", id: $id, label: $label, family: DesktopStyle::Omarchy,
            dark: None, resources: makepad_widgets_core::widgets_dir,
            script_mod: crate::script_mod,
        )
    };
}

macro_rules! own_sheet {
    ($id:literal, $label:literal) => {
        own_sheet!($id, $label, None)
    };
    ($id:literal, $label:literal, $dark:expr) => {
        sheet_entry!(
            dir: "themes", id: $id, label: $label, family: DesktopStyle::Omarchy,
            dark: $dark, resources: crate::sheets_dir,
            script_mod: crate::script_mod,
        )
    };
}

/// Every sheet here, each dark variant after its light one.
pub static SHEETS: [SheetEntry; 39] = [
    sheet!("cyberpunk", "Cyberpunk"),
    sheet!("aluminium", "Aluminium"),
    sheet!("ferrofluid", "Ferrofluid"),
    sheet!("segment-display", "Segment display"),
    sheet!("lacquer-red", "Lacquer red"),
    sheet!("safety-yellow", "Safety yellow"),
    sheet!("field-radio", "Field radio"),
    sheet!("steampunk-brass", "Steampunk brass"),
    sheet!("futuristic-metal", "Futuristic metal"),
    sheet!("concrete", "Concrete"),
    sheet!("handheld", "Handheld"),
    own_sheet!("neumorphic", "Neumorphic", Some("neumorphic-dark")),
    own_sheet!("neumorphic-dark", "Neumorphic dark"),
    own_sheet!("molded", "Molded"),
    own_sheet!("glossy", "Glossy"),
    own_sheet!("milled", "Milled"),
    own_sheet!("frosted-glass", "Frosted glass"),
    own_sheet!("liquid-glass", "Liquid glass"),
    own_sheet!("luminous", "Luminous"),
    own_sheet!("terminal", "Terminal"),
    own_sheet!("synthwave", "Synthwave"),
    own_sheet!("head-up-display", "Head-up display"),
    own_sheet!("futuristic-plastic", "Futuristic plastic"),
    own_sheet!("glossy-anthracite", "Glossy anthracite"),
    own_sheet!("porcelain-white", "Porcelain white"),
    own_sheet!("mecha-light", "Mecha light", Some("mecha-dark")),
    own_sheet!("mecha-dark", "Mecha dark"),
    own_sheet!("automotive", "Automotive"),
    own_sheet!("knitted", "Knitted"),
    own_sheet!("cardboard", "Cardboard"),
    own_sheet!("clay", "Clay"),
    own_sheet!("kids-toy", "Kids toy"),
    own_sheet!("bling", "Bling"),
    own_sheet!("art-deco", "Art deco"),
    own_sheet!("art-nouveau", "Art nouveau"),
    own_sheet!("chalkboard", "Chalkboard"),
    own_sheet!("blueprint", "Blueprint"),
    own_sheet!("kawaii", "Kawaii"),
    own_sheet!("pop-art", "Pop art"),
];

/// Add these sheets to the catalogue. Call it at startup, before the first
/// style load; calling it again changes nothing.
pub fn register() {
    desktop_style::register(&SHEETS);
}

/// Register the modules the sheets call (`mod.sdf.Cap`, the fader cap
/// engine; `mod.blobs`, the liquid glass ground's composer). A sheet names
/// them when it loads, so call it after the widget library's `script_mod`
/// and before the first style load.
pub fn script_mod(vm: &mut makepad_widgets_core::ScriptVm) {
    cap::script_mod(vm);
    blob::script_mod(vm);
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::*;
    use makepad_widgets_core::sheet_checks;

    fn full(vm: &mut ScriptVm) {
        register();
        makepad_widgets::script_mod(vm);
    }

    #[test]
    fn the_sheets_join_the_catalogue_once_after_the_librarys() {
        let before: Vec<&str> = desktop_style::catalogue().into_iter().map(|entry| entry.id).collect();
        register();
        register();
        let all = desktop_style::catalogue();
        let ids: Vec<&str> = all.iter().map(|entry| entry.id).collect();
        assert_eq!(&ids[..before.len()], &before[..], "the library's sheets stay first, in their order");
        for entry in &SHEETS {
            assert_eq!(ids.iter().filter(|id| **id == entry.id).count(), 1, "{} is not in the catalogue once", entry.id);
            assert!(desktop_style::find(entry.id).is_some_and(|found| std::ptr::eq(found, entry)));
        }
        let neumorphic = desktop_style::find("neumorphic").unwrap();
        assert_eq!(neumorphic.with_appearance(true).id, "neumorphic-dark");
        assert!(desktop_style::find("neumorphic-dark").unwrap().is_dark_variant());
        assert!(!desktop_style::picks().iter().any(|entry| entry.id == "neumorphic-dark"));
    }

    #[test]
    fn every_sheet_resolves_in_theme_resolver_without_errors() {
        use makepad_widgets_core::theme_tokens::{resolve_theme, BlendTheme, Scheme, ThemeResolver};

        register();
        let themes = BlendTheme::all();
        assert_eq!(themes.len(), Scheme::ALL.len() + desktop_style::catalogue().len(), "the resolver must see the bases, core sheets and extra sheets");
        let mut resolver = ThemeResolver::new(themes.clone());
        while resolver.step() {}
        assert!(resolver.errors().is_empty(), "scratch VM reported sheet errors: {:?}", resolver.errors());
        let cache = resolver.into_cache();
        assert_eq!(cache.len(), themes.len(), "every advertised theme must have a cache entry");
        for theme in themes {
            let values = cache.get(theme).unwrap_or_else(|| panic!("missing cached theme {theme:?}"));
            let minimum = if theme == BlendTheme::Base(Scheme::Skeleton) { 340 } else { 500 };
            assert!(values.len() > minimum, "{theme:?} resolved only {} scalar tokens", values.len());
        }

        let terminal = BlendTheme::Sheet("terminal");
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let reference = cx.with_vm(|vm| {
            makepad_widgets_core::script_mod(vm);
            resolve_theme(vm, terminal)
        });
        assert_eq!(cache.get(terminal), Some(&reference), "Terminal's scalars must match its full VM reload");
    }

    #[test]
    fn every_sheet_evaluates_and_names_its_base() {
        for entry in &SHEETS {
            sheet_checks::evaluates(full, entry);
        }
    }

    #[test]
    fn every_field_stands_at_the_height_its_sheet_gives_the_text_box() {
        for entry in &SHEETS {
            sheet_checks::field_row(full, entry);
        }
    }

    #[test]
    fn every_sheet_keeps_the_fallbacks_behind_its_own_face() {
        let checked: usize = SHEETS.iter().map(|entry| sheet_checks::font_fallbacks(full, entry)).sum();
        assert!(checked > 150, "only {checked} faces were read");
    }

    #[test]
    fn a_sheet_lays_the_window_ground_only_when_it_asks_for_one() {
        for entry in &SHEETS {
            sheet_checks::window_ground(full, entry);
        }
    }

    #[test]
    fn text_reads_on_its_ground_under_every_sheet() {
        for entry in &SHEETS {
            sheet_checks::contrast(full, entry);
        }
    }

    #[test]
    fn every_sheet_button_face_takes_the_host_colour() {
        for entry in &SHEETS {
            sheet_checks::button_faces_take_the_host_colour(entry);
        }
    }

    #[test]
    fn button_and_tab_ink_reads_on_its_face_under_every_sheet() {
        for entry in &SHEETS {
            sheet_checks::button_and_tab_contrast(full, entry);
        }
    }
}
