//! Application identities with artwork supplied by the active desktop style.
//! App code names an identity; renderers cache parsed SVGs and share source data.
//!
//! An icon may leave room for today's date: `<rect id="weekday">` and
//! `<rect id="day">` in its SVG are boxes the renderer fills with the local
//! weekday (`SUN`..`SAT`) and day of the month, in the rect's fill (the rect
//! itself paints nothing, `fill-opacity="0"`). The box's height is the
//! text's cap height and its width the widest the text may run.
use crate::{desktop_style::DesktopStyle, *};
pub use makepad_app_icons::canonical_name;
use makepad_app_icons::ICONS;
use makepad_draw::svg::{doc_base_transform, SvgDocument, SvgNode, SvgPaint, Transform2d};
use makepad_micro_serde::*;
use makepad_platform::script::timer::script_local_utc_offset_secs;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct IconAsset {
    pub name: String,
    pub svg: String,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Loads all artwork for the wire stylesheet, including locally added app IDs.
pub fn load_assets(style: DesktopStyle) -> Vec<IconAsset> {
    let mut assets: Vec<_> = ICONS
        .iter()
        .map(|icon| IconAsset {
            name: icon.name.into(),
            svg: icon.variants[style.icon_set()].into(),
        })
        .collect();
    #[cfg(not(target_arch = "wasm32"))]
    if let Ok(entries) = std::fs::read_dir(
        std::path::Path::new(crate::widgets_dir())
            .join("themes")
            .join(style.id())
            .join("icons"),
    ) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("svg") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !valid_name(name) {
                continue;
            }
            if let Ok(svg) = std::fs::read_to_string(&path) {
                if let Some(asset) = assets.iter_mut().find(|a| a.name == name) {
                    asset.svg = svg;
                } else {
                    assets.push(IconAsset {
                        name: name.into(),
                        svg,
                    });
                }
            }
        }
    }
    assets.sort_by(|a, b| a.name.cmp(&b.name));
    assets
}

#[derive(Default)]
struct IconCatalog {
    sources: HashMap<(usize, String), Arc<str>>,
}
pub fn install(cx: &mut Cx, style: DesktopStyle, assets: &[IconAsset]) {
    let catalog = cx.global::<IconCatalog>();
    // Preserve source identities when a style is reapplied unchanged. Parsed
    // geometry remains valid across appearance switches and isolate reloads.
    catalog
        .sources
        .retain(|(s, n), _| *s != style as usize || assets.iter().any(|a| a.name == *n));
    for asset in assets.iter().filter(|a| valid_name(&a.name)) {
        let key = (style as usize, asset.name.clone());
        if catalog
            .sources
            .get(&key)
            .is_none_or(|s| s.as_ref() != asset.svg)
        {
            catalog.sources.insert(key, Arc::from(asset.svg.as_str()));
        }
    }
}
pub fn source(cx: &mut Cx, style: DesktopStyle, name: &str) -> Arc<str> {
    let key = (style as usize, canonical_name(name).to_string());
    if let Some(source) = cx.global::<IconCatalog>().sources.get(&key) {
        return source.clone();
    }
    // Explicitly styled compositor draws can precede application registration.
    if !cx
        .global::<IconCatalog>()
        .sources
        .keys()
        .any(|(s, _)| *s == style as usize)
    {
        install(cx, style, &load_assets(style));
    }
    let catalog = cx.global::<IconCatalog>();
    catalog
        .sources
        .get(&key)
        .or_else(|| catalog.sources.get(&(style as usize, "app".into())))
        .cloned()
        .unwrap_or_else(|| Arc::from(ICONS.last().unwrap().variants[style.icon_set()]))
}

/// The part of today's date a slot shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DateField {
    Weekday,
    Day,
}

/// A box an icon leaves for live text, in the icon's logical coordinates,
/// with the ink the text takes.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DateSlot {
    field: DateField,
    rect: Rect,
    ink: Vec4f,
}

/// The date slots of a parsed icon; empty for icons without any.
fn date_slots(doc: &SvgDocument) -> Vec<DateSlot> {
    let (width, height) = doc.logical_size();
    let base = doc_base_transform(doc, 0.0, 0.0, width, height);
    let mut slots = Vec::new();
    let mut stack: Vec<(&SvgNode, Transform2d)> = doc.root.iter().map(|node| (node, base)).collect();
    while let Some((node, xf)) = stack.pop() {
        match node {
            SvgNode::Group(group) => {
                let xf = group.transform.then(&xf);
                stack.extend(group.children.iter().map(|child| (child, xf)));
            }
            SvgNode::Rect(r) => {
                let field = match r.id.as_deref() {
                    Some("weekday") => DateField::Weekday,
                    Some("day") => DateField::Day,
                    _ => continue,
                };
                let (red, green, blue, alpha) = match r.style.fill {
                    Some(SvgPaint::Color(red, green, blue, alpha)) => (red, green, blue, alpha),
                    Some(SvgPaint::CurrentColor) => r.style.color,
                    _ => continue,
                };
                let xf = r.transform.then(&xf);
                let (mut min, mut max) = (dvec2(f64::MAX, f64::MAX), dvec2(f64::MIN, f64::MIN));
                for (x, y) in [(r.x, r.y), (r.x + r.width, r.y), (r.x, r.y + r.height), (r.x + r.width, r.y + r.height)] {
                    let (x, y) = xf.apply(x, y);
                    min = dvec2(min.x.min(x as f64), min.y.min(y as f64));
                    max = dvec2(max.x.max(x as f64), max.y.max(y as f64));
                }
                slots.push(DateSlot { field, rect: Rect { pos: min, size: max - min }, ink: vec4(red, green, blue, alpha) });
            }
            _ => {}
        }
    }
    slots
}

const WEEKDAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
const DAYS: [&str; 31] = [
    "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16",
    "17", "18", "19", "20", "21", "22", "23", "24", "25", "26", "27", "28", "29", "30", "31",
];

/// A local calendar date as date slots show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IconDate {
    /// Days since 1970-01-01.
    days: i64,
    weekday: &'static str,
    day: &'static str,
}

impl IconDate {
    /// The date `local` seconds after 1970-01-01 00:00 on the local wall clock.
    fn at(local: i64) -> Self {
        let days = local.div_euclid(86_400);
        // The day of the month by Howard Hinnant's civil_from_days.
        let doe = (days + 719_468).rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        Self {
            days,
            weekday: WEEKDAYS[(days + 4).rem_euclid(7) as usize],
            day: DAYS[(doy - (153 * mp + 2) / 5) as usize],
        }
    }
}

/// Today's date, worked out once per local minute rather than per frame.
#[derive(Default)]
struct DateClock {
    minute: Option<(i64, IconDate)>,
}

impl DateClock {
    /// The date at `now` (epoch seconds), `offset` seconds east of UTC.
    fn today(&mut self, now: f64, offset: i64) -> IconDate {
        let local = (now.floor() as i64).saturating_add(offset);
        let minute = local.div_euclid(60);
        match self.minute {
            Some((at, date)) if at == minute => date,
            _ => {
                let date = IconDate::at(local);
                self.minute = Some((minute, date));
                date
            }
        }
    }
}

/// Seconds from `now` (epoch seconds) to the next local midnight.
fn secs_to_midnight(now: f64, offset: i64) -> f64 {
    86_400.0 - (now + offset as f64).rem_euclid(86_400.0)
}

/// The smallest cap height, in device pixels, worth drawing a date in.
const MIN_LEGIBLE_CAP_PX: f64 = 6.0;

/// Where each legible slot of an icon drawn into `rect` lands: its centre
/// (turned with the icon about the rect's centre) and its size.
fn place_slots(slots: &[DateSlot], logical: DVec2, rect: Rect, rotation: f32, dpi: f64) -> impl Iterator<Item = (&DateSlot, DVec2, DVec2)> {
    // As the icon's canvas is fitted: uniformly, centred in `rect`.
    let scale = (rect.size.x / logical.x).min(rect.size.y / logical.y);
    let origin = rect.pos + (rect.size - logical * scale) * 0.5;
    let centre = rect.pos + rect.size * 0.5;
    let (sin, cos) = (rotation as f64).sin_cos();
    slots.iter().filter_map(move |slot| {
        let size = slot.rect.size * scale;
        if !(size.y * dpi >= MIN_LEGIBLE_CAP_PX) {
            return None;
        }
        let d = origin + (slot.rect.pos + slot.rect.size * 0.5) * scale - centre;
        Some((slot, centre + dvec2(d.x * cos - d.y * sin, d.x * sin + d.y * cos), size))
    })
}

/// The text style date slots lay out in; drawn scaled to each slot.
const DATE_TEXT_PTS: f32 = 12.0;

fn new_date_text(cx: &mut Cx) -> DrawText {
    cx.with_vm(|vm| {
        let mut text = DrawText::script_new_with_default(vm);
        let theme = vm.module(id!(theme));
        let bold = vm.value(theme, id!(font_bold));
        if bold.as_object().is_some() {
            text.text_style = TextStyle::script_from_value(vm, bold);
        }
        text.text_style.font_size = DATE_TEXT_PTS;
        text
    })
}

/// Draws `label` with its caps filling `size` (its height, or its width
/// where the text runs wider), the ink centred on `centre`.
fn draw_in_slot(text: &mut DrawText, cx: &mut Cx2d, label: &str, centre: DVec2, size: DVec2, color: Vec4f) {
    text.font_scale = 1.0;
    let laid = text.layout(cx, 0.0, 0.0, None, false, Align::default(), label);
    let Some(row) = laid.rows.first() else { return };
    let cap = f64::from(if row.cap_height_in_lpxs > 0.0 { row.cap_height_in_lpxs } else { row.ascender_in_lpxs * 0.7 });
    let width = laid.size_in_lpxs.width as f64;
    if !(cap > 0.0 && width > 0.0) {
        return;
    }
    let scale = (size.y / cap).min(size.x / width);
    let baseline = row.origin_in_lpxs.y as f64 * scale;
    text.font_scale = scale as f32;
    text.color = color;
    text.draw_abs(cx, dvec2(centre.x - width * scale * 0.5, centre.y + cap * scale * 0.5 - baseline), label);
}

struct CachedIcon {
    source: Arc<str>,
    draw: DrawSvg,
    /// The canvas the artwork is fitted by.
    logical: DVec2,
    slots: Vec<DateSlot>,
}
#[derive(Default)]
pub struct AppIconDraw {
    icons: HashMap<(usize, String), CachedIcon>,
    /// Draws today's date into icons with date slots; made for the first.
    date_text: Option<DrawText>,
    clock: DateClock,
    /// Fires at the local midnight after the date last drawn.
    rollover: Timer,
    rollover_day: Option<i64>,
}
impl AppIconDraw {
    /// True when an icon drawn with today's date went stale (local midnight
    /// passed): its owner redraws. Owners showing such icons pass events here.
    pub fn rolled_over(&mut self, event: &Event) -> bool {
        if self.rollover.is_event(event).is_none() {
            return false;
        }
        self.rollover_day = None;
        true
    }

    /// Shared by widgets, window chrome, launchers and the compositor's shelves.
    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        name: &str,
        style: DesktopStyle,
        rect: Rect,
        opacity: f32,
        ink: Vec4f,
    ) {
        self.draw_rotated(cx, name, style, rect, opacity, ink, 0.0);
    }
    /// [`draw`](Self::draw) with the icon turned `rotation` radians about
    /// its centre (edit mode's jiggle).
    pub fn draw_rotated(
        &mut self,
        cx: &mut Cx2d,
        name: &str,
        style: DesktopStyle,
        rect: Rect,
        opacity: f32,
        ink: Vec4f,
        rotation: f32,
    ) {
        let name = canonical_name(name);
        let source = source(cx, style, name);
        let key = (style as usize, name.into());
        let Self { icons, date_text, clock, rollover, rollover_day } = self;
        let cached = icons.entry(key).or_insert_with(|| CachedIcon {
            source: Arc::from(""),
            draw: cx.with_vm(|vm| DrawSvg::script_new_with_default(vm)),
            logical: DVec2::default(),
            slots: Vec::new(),
        });
        if !Arc::ptr_eq(&cached.source, &source) {
            cached.draw.load_from_str(&source);
            // Icon canvases include intentional optical padding. Keep that
            // canvas instead of auto-cropping every identity to its ink bounds;
            // classic 16px grids then also stay on whole pixels at native size.
            if let Some(doc) = &cached.draw.svg_doc {
                let (width, height) = doc.logical_size();
                cached.draw.content_bounds = (0.0, 0.0, width, height);
                cached.logical = dvec2(width as f64, height as f64);
                cached.slots = date_slots(doc);
            } else {
                cached.slots.clear();
            }
            cached.source = source;
        }
        // Omarchy's semantic icons take the theme's ink, their date included.
        let tint = (style == DesktopStyle::Omarchy).then_some(ink);
        cached.draw.color = tint.unwrap_or(vec4(-1.0, -1.0, -1.0, -1.0));
        cached.draw.opacity = opacity;
        cached.draw.rotation = rotation;
        cached.draw.draw_abs(cx, rect);
        if cached.slots.is_empty() {
            return;
        }
        let (now, offset) = (Cx::time_now(), script_local_utc_offset_secs());
        let date = clock.today(now, offset);
        if *rollover_day != Some(date.days) {
            cx.stop_timer(*rollover);
            *rollover = cx.start_timeout(secs_to_midnight(now, offset));
            *rollover_day = Some(date.days);
        }
        let text = date_text.get_or_insert_with(|| new_date_text(cx));
        let dpi = cx.current_dpi_factor();
        for (slot, centre, size) in place_slots(&cached.slots, cached.logical, rect, rotation, dpi) {
            let label = match slot.field {
                DateField::Weekday => date.weekday,
                DateField::Day => date.day,
            };
            let ink = tint.unwrap_or(slot.ink);
            draw_in_slot(text, cx, label, centre, size, vec4(ink.x, ink.y, ink.z, ink.w * opacity));
        }
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*
    mod.widgets.AppIcon = set_type_default() do #(AppIcon::register_widget(vm)) {
        width: 24 height: 24
        name: "app"
        style: "auto"
        color: theme.color_text
        opacity: 1.0
    }
}
#[derive(Script, Widget)]
pub struct AppIcon {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[live]
    name: ArcStringMut,
    #[live]
    style: ArcStringMut,
    #[live]
    color: Vec4f,
    #[live(1.0)]
    opacity: f32,
    #[live(true)]
    #[visible]
    visible: bool,
    #[rust]
    resolved: DesktopStyle,
    #[rust]
    renderer: AppIconDraw,
    #[redraw]
    #[rust]
    area: Area,
}
impl ScriptHook for AppIcon {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
        // `auto` draws the installed sheet's family, or this platform's
        // with none; a name draws the family of that sheet.
        self.resolved = if self.style.as_ref() == "auto" {
            if desktop_style::current_name(vm).is_some() {
                desktop_style::current_style(vm)
            } else if cfg!(target_os = "ios") {
                DesktopStyle::Ios
            } else if cfg!(target_os = "android") {
                DesktopStyle::Android
            } else if cfg!(target_os = "macos") {
                DesktopStyle::Macos
            } else if cfg!(target_os = "windows") {
                DesktopStyle::Windows
            } else {
                DesktopStyle::Omarchy
            }
        } else {
            desktop_style::find(self.style.as_ref()).map(|entry| entry.family).unwrap_or_default()
        };
    }
}
impl AppIcon {
    pub fn set_size(&mut self, cx: &mut Cx, size: f64) {
        self.walk.width = Size::Fixed(size);
        self.walk.height = Size::Fixed(size);
        self.area.redraw(cx);
    }

    pub fn set_name(&mut self, cx: &mut Cx, name: &str) {
        if self.name.as_ref() != name {
            self.name.set(name);
            self.area.redraw(cx);
        }
    }
}
impl Widget for AppIcon {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Image;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.renderer.rolled_over(event) {
            self.area.redraw(cx);
        }
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        if !self.visible {
            return DrawStep::done();
        }
        let rect = cx.walk_turtle_with_area(&mut self.area, walk);
        self.renderer.draw(
            cx,
            self.name.as_ref(),
            self.resolved,
            rect,
            self.opacity,
            self.color,
        );
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_identity_has_distinct_artwork_for_every_desktop() {
        use makepad_draw::svg::{parse_svg_with, SvgParseOptions};
        for icon in ICONS {
            for (i, svg) in icon.variants.iter().enumerate() {
                assert!(svg.contains("<svg"), "{} {i}", icon.name);
                let doc = parse_svg_with(svg, &SvgParseOptions::compat())
                    .unwrap_or_else(|err| panic!("{} {i}: {err}", icon.name));
                assert!(doc.viewbox.is_some() && doc.compute_bounds().is_some(), "{} {i}", icon.name);
                // Document glyphs may be shared by closely related families.
                for other in &icon.variants[..if icon.name.starts_with("file-") {0}else{i}] {
                    assert_ne!(svg, other, "{} {i}", icon.name);
                }
            }
        }
    }
    #[test]
    fn dates_read_as_their_weekday_and_day_of_the_month() {
        for (secs, weekday, day) in [
            (0, "THU", "1"),
            (-86_400, "WED", "31"),
            (951_782_400, "TUE", "29"),
            (1_711_843_200, "SUN", "31"),
            (1_797_552_000, "FRI", "18"),
            (1_798_675_200, "THU", "31"),
            (1_798_761_600, "FRI", "1"),
            (-2_203_891_200, "THU", "1"),
        ] {
            for at in [secs, secs + 86_399] {
                let date = IconDate::at(at);
                assert_eq!((date.weekday, date.day, date.days), (weekday, day, secs.div_euclid(86_400)), "{at}");
            }
        }
    }
    #[test]
    fn the_minute_cache_rolls_the_date_over_at_local_midnight() {
        let midnight = 1_797_552_000.0; // Friday 2026-12-18 00:00 UTC
        let mut clock = DateClock::default();
        let thursday = clock.today(midnight - 30.0, 0);
        assert_eq!((thursday.weekday, thursday.day), ("THU", "17"));
        assert_eq!(clock.minute.map(|(minute, _)| minute), Some(((midnight - 60.0) / 60.0) as i64));
        assert_eq!(clock.today(midnight - 0.5, 0), thursday);
        assert_eq!(secs_to_midnight(midnight - 30.0, 0), 30.0);
        let friday = clock.today(midnight, 0);
        assert_eq!((friday.weekday, friday.day, friday.days), ("FRI", "18", thursday.days + 1));
        assert_eq!(secs_to_midnight(midnight, 0), 86_400.0);
        // The local wall clock decides: an hour east of UTC the day turns an hour sooner.
        assert_eq!(clock.today(midnight - 3600.0, 3600), friday);
        assert_eq!(clock.today(midnight + 3599.0, -3600), thursday);
        assert_eq!(secs_to_midnight(midnight - 3600.0 - 30.0, 3600), 30.0);
    }
    #[test]
    fn calendars_carry_date_slots_and_other_icons_none() {
        use makepad_draw::svg::{parse_svg_with, SvgParseOptions};
        for icon in ICONS {
            for (set, svg) in makepad_app_icons::SETS.iter().zip(icon.variants) {
                let doc = parse_svg_with(svg, &SvgParseOptions::compat()).unwrap();
                let slots = date_slots(&doc);
                if icon.name != "calendar" {
                    assert!(slots.is_empty(), "{set}/{}", icon.name);
                    continue;
                }
                let (width, height) = doc.logical_size();
                let field = |field| slots.iter().find(|s| s.field == field).copied();
                let day = field(DateField::Day).unwrap_or_else(|| panic!("{set}"));
                assert_eq!(slots.len(), if *set == "omarchy" { 1 } else { 2 }, "{set}");
                for slot in &slots {
                    let r = slot.rect;
                    assert!(r.pos.x >= 0.0 && r.pos.y >= 0.0 && r.size.x > 0.0 && r.size.y > 0.0
                        && r.pos.x + r.size.x <= width as f64 && r.pos.y + r.size.y <= height as f64, "{set}");
                    assert_eq!(slot.ink.w, 1.0, "{set}");
                }
                if let Some(weekday) = field(DateField::Weekday) {
                    assert!(weekday.rect.pos.y + weekday.rect.size.y <= day.rect.pos.y, "{set}");
                    assert_eq!(weekday.ink, vec4(1.0, 1.0, 1.0, 1.0), "{set}");
                }
                if *set == "macos" {
                    assert_eq!(day.rect, Rect { pos: dvec2(8.0, 28.5), size: dvec2(48.0, 24.0) });
                }
            }
        }
    }
    #[test]
    fn slots_follow_the_fitted_turned_icon_and_skip_illegible_text() {
        let slot = |field, x, y, w, h| DateSlot { field, rect: Rect { pos: dvec2(x, y), size: dvec2(w, h) }, ink: vec4(1.0, 1.0, 1.0, 1.0) };
        let slots = [slot(DateField::Weekday, 17.0, 8.2, 30.0, 7.6), slot(DateField::Day, 8.0, 28.5, 48.0, 24.0)];
        let logical = dvec2(64.0, 64.0);
        // A 128px tall, 256px wide box: the canvas doubles and centres.
        let wide = Rect { pos: dvec2(100.0, 50.0), size: dvec2(256.0, 128.0) };
        let near = |a: DVec2, b: DVec2| (a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9;
        let placed: Vec<_> = place_slots(&slots, logical, wide, 0.0, 1.0).collect();
        assert_eq!(placed.len(), 2);
        for ((slot, centre, size), (field, want_centre, want_size)) in placed.into_iter().zip([
            (DateField::Weekday, dvec2(228.0, 74.0), dvec2(60.0, 15.2)),
            (DateField::Day, dvec2(228.0, 131.0), dvec2(96.0, 48.0)),
        ]) {
            assert!(slot.field == field && near(centre, want_centre) && near(size, want_size), "{field:?}: {centre:?} {size:?}");
        }
        // A quarter turn carries the day's centre with the artwork.
        let icon = Rect { pos: dvec2(0.0, 0.0), size: dvec2(64.0, 64.0) };
        let (_, centre, _) = place_slots(&slots[1..], logical, icon, std::f32::consts::FRAC_PI_2, 1.0).next().unwrap();
        assert!((centre.x - 23.5).abs() < 1e-6 && (centre.y - 32.0).abs() < 1e-6, "{centre:?}");
        // At 24px the weekday's caps are under three pixels: only the day draws,
        // until a dense display has the pixels for both.
        let small = Rect { pos: dvec2(0.0, 0.0), size: dvec2(24.0, 24.0) };
        let fields = |dpi| place_slots(&slots, logical, small, 0.0, dpi).map(|(s, _, _)| s.field).collect::<Vec<_>>();
        assert_eq!(fields(1.0), [DateField::Day]);
        assert_eq!(fields(3.0), [DateField::Weekday, DateField::Day]);
    }
    #[test]
    fn package_and_directory_aliases_resolve_to_bundled_icons() {
        for (alias, id) in [
            ("makepad-app-score", "score"),
            ("makepad-mail", "mail"),
            ("makepad-app-notes", "notes"),
            ("makepad-calendar", "calendar"),
            ("makepad-app-reminders", "reminders"),
            ("makepad-calculator", "calculator"),
            ("makepad-fab", "fab"),
            ("makepad-app-sandbox", "sandbox"),
            ("makepad-app-synth", "synth"),
            ("makepad-app-msh", "msh"),
            ("makepad-app-write", "write"),
            ("makepad-dso", "dso"),
            ("dso_os", "dso"),
            ("makepad-app-xr-bridge", "xrbridge"),
            ("xr_bridge", "xrbridge"),
            ("makepad-app-ai-hub", "aihub"),
            ("makepad-example-splash-live", "splash"),
            ("splash_live", "splash"),
            ("makepad-app-makepados-installer", "arch-installer"),
            ("makepados_installer", "arch-installer"),
            ("arch_installer", "arch-installer"),
            ("makepad-app-agent-vm", "agent_vm"),
            ("makepad-app-deskhost", "desklink"),
            ("makepad-app-devhub-panel", "devhub"),
            ("devhub_panel", "devhub"),
            ("browser_host", "browser"),
            ("makepad-app-wm", "applications"),
            ("wm-all", "applications"),
            ("wm-phone", "applications"),
            ("makepad-runner", "applications"),
        ] {
            assert_eq!(canonical_name(alias), id, "{alias}");
            assert_eq!(canonical_name(id), id);
            assert!(ICONS.iter().any(|icon| icon.name == id), "{id}");
        }
    }
    #[test]
    fn reapply_reuses_sources_edits_invalidate_and_missing_icons_fall_back() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut assets = load_assets(DesktopStyle::Macos);
        install(&mut cx, DesktopStyle::Macos, &assets);
        let original = source(&mut cx, DesktopStyle::Macos, "terminal");
        install(&mut cx, DesktopStyle::Macos, &assets);
        assert!(Arc::ptr_eq(
            &original,
            &source(&mut cx, DesktopStyle::Macos, "terminal")
        ));
        assets
            .iter_mut()
            .find(|a| a.name == "terminal")
            .unwrap()
            .svg
            .push_str("\n");
        install(&mut cx, DesktopStyle::Macos, &assets);
        assert!(!Arc::ptr_eq(
            &original,
            &source(&mut cx, DesktopStyle::Macos, "terminal")
        ));
        assert!(Arc::ptr_eq(
            &source(&mut cx, DesktopStyle::Macos, "unknown"),
            &source(&mut cx, DesktopStyle::Macos, "app")
        ));
        assert!(!valid_name("../secret"));
    }
}
