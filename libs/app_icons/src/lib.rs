//! The app identity artwork of every desktop style: one SVG per app and
//! style, compiled in. widgets-core's `app_icon` draws them for window
//! chrome, launchers and shelves; Motion documents name them as
//! `<style>/<app>` (`icon("macos/mail")`).

/// The styles' icon sets, in the order of [`BundledIcon::variants`] (a
/// desktop style's `icon_set()` indexes it).
pub const SETS: [&str; 6] = ["omarchy", "macos", "windows", "windows-2000", "ios", "android"];

/// One app identity: its name and its markup in each set of [`SETS`].
pub struct BundledIcon {
    pub name: &'static str,
    pub variants: [&'static str; 6],
}

macro_rules! icon {
    ($name:literal) => {
        BundledIcon {
            name: $name,
            variants: [
                include_str!(concat!("../../../widgets/themes/omarchy/icons/", $name, ".svg")),
                include_str!(concat!("../../../widgets/themes/macos/icons/", $name, ".svg")),
                include_str!(concat!("../../../widgets/themes/windows/icons/", $name, ".svg")),
                include_str!(concat!("../../../widgets/themes/windows-2000/icons/", $name, ".svg")),
                include_str!(concat!("../../../widgets/themes/ios/icons/", $name, ".svg")),
                include_str!(concat!("../../../widgets/themes/android/icons/", $name, ".svg")),
            ],
        }
    };
}

/// Every bundled app identity.
pub static ICONS: &[BundledIcon] = &[
    icon!("applications"),
    icon!("browser"),
    icon!("files"),
    icon!("terminal"),
    icon!("mixer"),
    icon!("amp"),
    icon!("code"),
    icon!("codedb"),
    icon!("task"),
    icon!("sheets"),
    icon!("photos"),
    icon!("camera"),
    icon!("clock"),
    icon!("weather"),
    icon!("finance"),
    icon!("mail"),
    icon!("notes"),
    icon!("calendar"),
    icon!("reminders"),
    icon!("calculator"),
    icon!("fabric"),
    icon!("score"),
    icon!("maths"),
    icon!("video"),
    icon!("route"),
    icon!("robot"),
    icon!("vj"),
    icon!("fab"),
    icon!("studio"),
    icon!("scope"),
    icon!("image"),
    icon!("pdf"),
    icon!("aichat"),
    icon!("translator"),
    icon!("settings"),
    icon!("counter"),
    icon!("write"),
    icon!("sandbox"),
    icon!("stage"),
    icon!("synth"),
    icon!("town"),
    icon!("msh"),
    icon!("dso"),
    icon!("looper"),
    icon!("flow"),
    icon!("story"),
    icon!("party"),
    icon!("aihub"),
    icon!("xrbridge"),
    icon!("devhub"),
    icon!("desklink"),
    icon!("arch-installer"),
    icon!("agent_vm"),
    icon!("splash"),
    icon!("box3d"),
    icon!("storybook"),
    icon!("app"),
    icon!("file-folder"),
    icon!("file-generic"),
    icon!("file-image"),
    icon!("file-text"),
    icon!("file-code"),
    icon!("file-audio"),
    icon!("file-video"),
    icon!("file-archive"),
    icon!("file-pdf"),
];

/// The icon key shared by a registry ID, package name and directory spelling.
pub fn canonical_name(name: &str) -> &str {
    let name = name.strip_prefix("makepad-").unwrap_or(name);
    let name = name.strip_prefix("app-")
        .or_else(|| name.strip_prefix("example-"))
        .unwrap_or(name);
    match name {
        "xr-bridge" | "xr_bridge" => "xrbridge",
        "ai-hub" | "ai_hub" => "aihub",
        "splash-live" | "splash_live" => "splash",
        "makepados-installer" | "makepados_installer" | "arch_installer" => "arch-installer",
        "dso-os" | "dso_os" => "dso",
        "agent-vm" => "agent_vm",
        "deskhost" => "desklink",
        "devhub-panel" | "devhub_panel" => "devhub",
        "browser-host" | "browser_host" => "browser",
        "wm" | "wm-all" | "wm-phone" | "runner" => "applications",
        _ => name,
    }
}

/// The markup of `name` in `set` (one of [`SETS`]).
pub fn icon(set: &str, name: &str) -> Option<&'static str> {
    let index = SETS.iter().position(|s| *s == set)?;
    ICONS.iter().find(|icon| icon.name == name).map(|icon| icon.variants[index])
}

// Exercise the workspace parsers without adding runtime dependencies to the artwork.
#[cfg(test)]
#[path = "../../strict_json/src/lib.rs"]
pub mod json;
#[cfg(test)]
#[path = "../../svg/src/xml.rs"]
pub mod xml;
#[cfg(test)]
#[path = "../../svg/src/path.rs"]
pub mod path;
#[cfg(test)]
#[path = "../../svg/src/path_data.rs"]
pub mod path_data;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_sets_have_scalable_text_free_artwork() {
        for entry in ICONS {
            for (set, svg) in SETS.into_iter().zip(entry.variants) {
                let id = format!("{set}/{}", entry.name);
                let doc = xml::parse_xml_arena(svg, xml::MAX_XML_NODES);
                let root = &doc.nodes[doc.root.expect(&id)];
                assert_eq!(root.tag, "svg", "{id}");
                assert!(!doc.truncated_nodes && svg.trim_end().ends_with("</svg>"), "{id}");
                let bounds: Vec<f32> = root.attr("viewbox").expect(&id)
                    .split_whitespace().map(|n| n.parse().expect(&id)).collect();
                assert!(bounds.len() == 4 && bounds.iter().all(|n| n.is_finite())
                    && bounds[2] > 0.0 && bounds[3] > 0.0, "{id}");
                assert!(doc.nodes.iter().any(|n| matches!(n.tag.as_str(),
                    "path" | "rect" | "circle" | "ellipse" | "polygon" | "line")), "{id}");
                for node in &doc.nodes {
                    assert_ne!(node.tag, "text", "{id}");
                    if node.tag == "path" {
                        let mut shape = path::VectorPath::new();
                        path_data::parse_path_data(node.attr("d").expect(&id), &mut shape);
                        assert!(shape.cmds.len() > 1, "{id}");
                    }
                }
            }
        }
    }

    /// The calendar shows today's date live: widgets-core draws it into the
    /// `weekday` and `day` slots, rects that paint nothing and carry the
    /// text's ink. The day sits in the middle of the page, and no baked date
    /// shows through: every shape either encloses a slot as its background or
    /// stays clear of it.
    #[test]
    fn calendar_date_slots_are_clear_and_balanced_on_the_page() {
        use path::PathCmd::*;
        for set in SETS {
            let svg = icon(set, "calendar").unwrap();
            let doc = xml::parse_xml_arena(svg, xml::MAX_XML_NODES);
            let num = |node: &xml::XmlArenaNode, key: &str| node.attr(key).map_or(0.0, |v| v.parse::<f32>().unwrap());
            // [left, top, right, bottom] without the stroke, and the stroke's half width.
            let bounds = |node: &xml::XmlArenaNode| -> Option<([f32; 4], f32)> {
                assert!(node.attr("transform").is_none(), "{set}");
                let stroked = node.attr("stroke").is_some_and(|s| s != "none");
                let half = if stroked { num(node, "stroke-width") / 2.0 } else { 0.0 };
                let (x, y) = (num(node, "x"), num(node, "y"));
                let (cx, cy, r) = (num(node, "cx"), num(node, "cy"), num(node, "r"));
                let b = match node.tag.as_str() {
                    "rect" => [x, y, x + num(node, "width"), y + num(node, "height")],
                    "circle" => [cx - r, cy - r, cx + r, cy + r],
                    "path" => {
                        let mut shape = path::VectorPath::new();
                        path_data::parse_path_data(node.attr("d").unwrap(), &mut shape);
                        // Control points too, so a curve cannot hide overshoot.
                        let mut b = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
                        for cmd in shape.cmds {
                            let points = match cmd {
                                MoveTo(x, y) | LineTo(x, y) => [(x, y); 3],
                                BezierTo(ax, ay, bx, by, x, y) => [(ax, ay), (bx, by), (x, y)],
                                Close | Winding(_) => continue,
                            };
                            for (x, y) in points {
                                b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                            }
                        }
                        b
                    }
                    _ => return None,
                };
                assert!(b[0] < b[2] && b[1] < b[3], "{set}/{}", node.tag);
                Some((b, half))
            };
            assert!(doc.nodes.iter().all(|n| n.attr("id") != Some("nine")), "{set}");
            let slot = |id: &str| {
                let node = doc.nodes.iter().find(|n| n.attr("id") == Some(id))?;
                assert_eq!(node.tag, "rect", "{set}/{id}");
                assert_eq!(node.parent, doc.root, "{set}/{id}");
                assert_eq!(node.attr("fill-opacity"), Some("0"), "{set}/{id} must paint nothing");
                assert!(node.attr("fill").is_some_and(|f| f.starts_with('#')), "{set}/{id} carries the text's ink");
                Some(bounds(node).unwrap().0)
            };
            let page = doc.nodes.iter().find(|n| n.attr("id") == Some("page")).expect(set);
            let ([left, top, right, bottom], border) = bounds(page).unwrap();
            let (left, top, right, bottom) = (left + border, top + border, right - border, bottom - border);
            let day = slot("day").expect(set);
            let (above, below) = (day[1] - top, bottom - day[3]);
            assert!(above > 0.0 && below > 0.0 && (above - below).abs() <= 0.01,
                "{set}: {above} above the day, {below} below");
            let (before, after) = (day[0] - left, right - day[2]);
            assert!(before > 0.0 && after > 0.0 && (before - after).abs() <= 0.01,
                "{set}: {before} left of the day, {after} right");
            // The outline set's rings leave its header no room for a weekday.
            let weekday = slot("weekday");
            assert_eq!(weekday.is_some(), set != "omarchy", "{set}");
            if let Some(weekday) = weekday {
                assert!(weekday[3] <= top - border && weekday[1] >= 0.0, "{set}: the weekday sits in the header");
                assert!(((weekday[0] + weekday[2]) - (left + right)).abs() <= 0.01, "{set}: the weekday is centered");
            }
            let slots: Vec<[f32; 4]> = [Some(day), weekday].into_iter().flatten().collect();
            for node in &doc.nodes {
                if matches!(node.attr("id"), Some("day" | "weekday")) {
                    continue;
                }
                let Some((b, half)) = bounds(node) else { continue };
                let ink = [b[0] - half, b[1] - half, b[2] + half, b[3] + half];
                for s in &slots {
                    let encloses = ink[0] <= s[0] && ink[1] <= s[1] && ink[2] >= s[2] && ink[3] >= s[3];
                    let clear = ink[2] <= s[0] || ink[0] >= s[2] || ink[3] <= s[1] || ink[1] >= s[3];
                    assert!(encloses || clear, "{set}: a {} {ink:?} draws into the date slot {s:?}", node.tag);
                }
            }
        }
    }

    #[test]
    fn visible_and_launchable_apps_have_dedicated_artwork() {
        let check = |id: &str| {
            let name = canonical_name(id);
            for set in SETS {
                let svg = icon(set, name).unwrap_or_else(|| panic!("missing {set}/{id}"));
                assert_ne!(svg.trim(), icon(set, "app").unwrap().trim(), "{set}/{id}");
            }
        };
        let apps = json::parse(include_bytes!("../../app_registry/apps.json")).unwrap();
        for app in apps.as_arr().unwrap() {
            let flag = |key| app.get(key).unwrap().as_bool().unwrap();
            if flag("menu_visible") || flag("wm_launchable") {
                let id = app.get("id").unwrap().as_str().unwrap();
                check(id);
                for key in ["package", "bin"] {
                    let alias = app.get(key).unwrap().as_str().unwrap();
                    assert_eq!(canonical_name(alias), canonical_name(id), "{id}/{alias}");
                }
            }
        }
        for id in ["sandbox", "stage", "synth", "fab", "town", "msh", "write", "settings",
                   "dso", "aihub", "devhub", "desklink", "agent_vm", "storybook"] {
            check(id);
        }
    }

    /// Every SVG in each style's icons folder is in the table, so a new
    /// app's artwork cannot be left out of it.
    #[test]
    fn the_table_holds_every_themes_icons() {
        for set in SETS {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../widgets/themes").join(set).join("icons");
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("svg") {
                    continue;
                }
                let stem = path.file_stem().unwrap().to_str().unwrap();
                assert!(icon(set, stem).is_some(), "{set}/{stem} is not in ICONS");
            }
        }
    }
}
