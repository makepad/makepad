//! Wallpaper & Appearance: the desktop's look, a preview of it, and where
//! the wallpaper comes from: the theme, a gradient, a moving background, a
//! picture of the person's own, or one the AI Hub makes.

use super::{Model, Out};
use crate::wire::{AiAction, AiState, AiStatus, GalleryItem};
use makepad_wm_api::os_settings::*;
use makepad_widgets::makepad_platform::file_dialogs::{FileDialog, FileDialogAction};
use makepad_widgets::makepad_platform::thread::{Class, SignalToUI, TaskHandle};
use makepad_widgets::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const IMPORT_DIALOG: LiveId = id!(settings_wallpaper_import);
const TILES_PER_ROW: usize = 3;

/// (the style sheet's id, whether it has a dark look)
const STYLES: [(&str, bool); 4] = [("macos", true), ("windows", true), ("windows-2000", false), ("omarchy", false)];
const MODES: [ThemeMode; 3] = [ThemeMode::Light, ThemeMode::Dark, ThemeMode::Auto];
const FITS: [WallpaperFit; 3] = [WallpaperFit::Fill, WallpaperFit::Fit, WallpaperFit::Center];
const SHADERS: [&str; 4] = ["starfield", "terrain", "crystal", "flow"];

const ACCENTS: [(AccentColor, u32); 8] = [
    (AccentColor::Blue, 0x0a84ff),
    (AccentColor::Purple, 0xbf5af2),
    (AccentColor::Pink, 0xff375f),
    (AccentColor::Red, 0xff453a),
    (AccentColor::Orange, 0xff9f0a),
    (AccentColor::Yellow, 0xffd60a),
    (AccentColor::Green, 0x32d74b),
    (AccentColor::Graphite, 0x8e8e93),
];

fn accent_ids() -> [LiveId; 8] {
    [
        id!(accent_blue),
        id!(accent_purple),
        id!(accent_pink),
        id!(accent_red),
        id!(accent_orange),
        id!(accent_yellow),
        id!(accent_green),
        id!(accent_graphite),
    ]
}

fn styles() -> [(LiveId, AiWallpaperStyle); 7] {
    use AiWallpaperStyle as S;
    [
        (id!(style_minimal), S::MinimalistGlass),
        (id!(style_landscape), S::AlpineLandscape),
        (id!(style_abstract), S::AbstractFluid),
        (id!(style_architectural), S::JapaneseArchitecture),
        (id!(style_nebula), S::SpaceNebula),
        (id!(style_isometric), S::IsometricStudio),
        (id!(style_custom), S::Custom),
    ]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourceTab {
    #[default]
    Theme,
    Gradient,
    Shader,
    Image,
    Ai,
}

impl SourceTab {
    pub const ALL: [SourceTab; 5] = [SourceTab::Theme, SourceTab::Gradient, SourceTab::Shader, SourceTab::Image, SourceTab::Ai];

    pub fn of(source: &WallpaperSource) -> SourceTab {
        match source {
            WallpaperSource::Theme => SourceTab::Theme,
            WallpaperSource::StyleGradient => SourceTab::Gradient,
            WallpaperSource::Shader(_) => SourceTab::Shader,
            WallpaperSource::Image(_) => SourceTab::Image,
            WallpaperSource::AiGenerated(_) => SourceTab::Ai,
        }
    }

    pub fn from_name(name: &str) -> Option<SourceTab> {
        let at = ["theme", "gradient", "shader", "image", "ai"].iter().position(|n| *n == name)?;
        Some(SourceTab::ALL[at])
    }
}

/// What the page keeps that is not a setting.
#[derive(Default)]
pub struct PageState {
    /// A tab looked at, over the one the wallpaper is from.
    pub tab: Option<SourceTab>,
    /// The person's pictures, newest first, then the desktop's that are not among them.
    pictures: Vec<String>,
    /// The picture each tile asked for: one that cannot be shown is not asked for again at every draw.
    asked: HashMap<WidgetUid, String>,
    models: Vec<String>,
    importing: Option<TaskHandle<Result<(), String>>>,
    notice: String,
}

/// The index of the style the settings name; an empty or unknown sheet is
/// taken for `fallback`'s family.
pub fn style_index(sheet: &str, fallback: &str) -> usize {
    let sheet = if sheet.is_empty() { fallback } else { sheet };
    let light = sheet.strip_suffix("-dark").unwrap_or(sheet);
    STYLES.iter().position(|(id, _)| *id == light).unwrap_or(0)
}

/// Whether the preview draws the dark look.
pub fn preview_dark(appearance: &AppearanceSettings, hosted_dark: bool) -> bool {
    match appearance.theme_mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::Auto => hosted_dark,
    }
}

fn hosted_sheet() -> String {
    std::env::var("MAKEPAD_WIDGET_STYLE").unwrap_or_default()
}

/// Whether `path` names a picture the desktop can show.
pub fn is_picture(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["png", "jpg", "jpeg", "webp"].iter().any(|k| e.eq_ignore_ascii_case(k)))
}

pub fn list_pictures(ai: &AiStatus) -> Vec<String> {
    let mut found: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&ai.pictures_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| is_picture(&e.path()))
        .map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            (modified, e.path().to_string_lossy().into_owned())
        })
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, path)| path).chain(ai.shipped.iter().cloned()).collect()
}

/// Copies `from` into `dir` under a name not taken there.
pub fn import_picture(from: &Path, dir: &Path) -> Result<PathBuf, String> {
    if !is_picture(from) {
        return Err("only PNG, JPEG and WebP pictures".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stem = from.file_stem().and_then(|s| s.to_str()).unwrap_or("picture");
    let extension = from.extension().and_then(|s| s.to_str()).unwrap_or("png");
    let mut to = dir.join(format!("{stem}.{extension}"));
    let mut n = 2;
    while to.exists() {
        to = dir.join(format!("{stem} {n}.{extension}"));
        n += 1;
    }
    let part = to.with_extension("part");
    std::fs::copy(from, &part)
        .and_then(|_| std::fs::rename(&part, &to))
        .map_err(|e| {
            let _ = std::fs::remove_file(&part);
            e.to_string()
        })?;
    Ok(to)
}

/// Copies the pictures in on a pool worker.
pub fn import(cx: &mut Cx, state: &mut PageState, model: &Model, paths: Vec<PathBuf>) {
    let dir = model.ai.pictures_dir.clone();
    if dir.is_empty() {
        state.notice = "Pictures can be added when this window is on a MakepadOS desktop.".into();
        return;
    }
    if state.importing.is_some() {
        state.notice = "Still copying the last pictures; add these again in a moment.".into();
        return;
    }
    let task = cx.task_pool().submit(Class::Background, move || {
        let result = paths.iter().try_for_each(|path| import_picture(path, Path::new(&dir)).map(|_| ()));
        SignalToUI::set_ui_signal();
        result
    });
    match task {
        Ok(task) => {
            state.importing = Some(task);
            state.notice = "Adding…".into();
        }
        Err(error) => state.notice = format!("Could not add: {error}"),
    }
}

/// True when a finished import changed what the page shows.
pub fn poll_import(state: &mut PageState, model: &Model) -> bool {
    let Some(result) = state.importing.as_mut().and_then(TaskHandle::try_take) else { return false };
    state.importing = None;
    state.notice = match result {
        Ok(Ok(())) => String::new(),
        Ok(Err(error)) => format!("Could not add: {error}"),
        Err(error) => format!("Could not add: {error}"),
    };
    rescan(state, model);
    true
}

/// The pictures on disk, read again after the window manager spoke.
pub fn rescan(state: &mut PageState, model: &Model) {
    state.pictures = list_pictures(&model.ai);
    state.asked.clear();
}

fn rgb(hex: u32) -> Vec4f {
    vec4(((hex >> 16) & 0xff) as f32 / 255.0, ((hex >> 8) & 0xff) as f32 / 255.0, (hex & 0xff) as f32 / 255.0, 1.0)
}

pub fn sync(view: &View, cx: &mut Cx, model: &Model, state: &mut PageState, hosted_dark: bool) {
    let appearance = &model.settings.appearance;
    let wallpaper = &model.settings.wallpaper;
    let ai = &wallpaper.ai;

    let style = style_index(&appearance.desktop_sheet, &hosted_sheet());
    view.segmented_control(cx, ids!(desktop_style)).set_selected(cx, style);
    if let Some(at) = MODES.iter().position(|m| *m == appearance.theme_mode) {
        view.segmented_control(cx, ids!(theme_mode)).set_selected(cx, at);
    }
    for (id, (accent, _)) in accent_ids().into_iter().zip(ACCENTS) {
        view.widget(cx, &[id]).widget(cx, ids!(ring)).set_visible(cx, appearance.accent_color == accent);
    }

    let tab = state.tab.unwrap_or(SourceTab::of(&wallpaper.source));
    if let Some(at) = SourceTab::ALL.iter().position(|t| *t == tab) {
        view.segmented_control(cx, ids!(source)).set_selected(cx, at);
    }
    if let Some(at) = FITS.iter().position(|f| *f == wallpaper.fit) {
        view.segmented_control(cx, ids!(fit)).set_selected(cx, at);
    }
    view.widget(cx, ids!(dim)).check_box(cx, ids!(toggle)).set_active(cx, wallpaper.dim_in_dark_mode, Animate::No);
    view.widget(cx, ids!(tab_shader)).set_visible(cx, tab == SourceTab::Shader);
    view.widget(cx, ids!(tab_image)).set_visible(cx, tab == SourceTab::Image);
    view.widget(cx, ids!(tab_ai)).set_visible(cx, tab == SourceTab::Ai);
    if let WallpaperSource::Shader(name) = &wallpaper.source {
        if let Some(at) = SHADERS.iter().position(|s| s == name) {
            view.segmented_control(cx, ids!(shader)).set_selected(cx, at);
        }
    }

    view.label(cx, ids!(pictures_note)).set_text(
        cx,
        if !state.notice.is_empty() {
            &state.notice
        } else if state.pictures.is_empty() {
            "Drop a PNG, JPEG or WebP picture here, or choose one."
        } else {
            "Drop pictures here to add them."
        },
    );
    view.widget(cx, ids!(pictures)).set_visible(cx, !state.pictures.is_empty());

    // AI
    let status = &model.ai;
    let generating = status.state == AiState::Generating;
    let banner = if !model.connected {
        "Offline: not connected to the desktop, so no AI Hub can be asked.".to_string()
    } else {
        match status.state {
            AiState::Offline => format!("Offline: {}", status.message),
            AiState::Failed => format!("The last wallpaper failed: {}", status.message),
            _ => String::new(),
        }
    };
    view.widget(cx, ids!(ai_banner)).set_visible(cx, !banner.is_empty());
    view.label(cx, ids!(ai_banner_text)).set_text(cx, &banner);
    let input = view.text_input(cx, ids!(prompt));
    if input.text() != ai.prompt && !input.key_focus(cx) {
        input.set_text(cx, &ai.prompt);
    }
    for (id, preset) in styles() {
        view.widget(cx, &[id]).as_chip().set_selected(cx, ai.style_preset == preset);
    }
    view.widget(cx, ids!(style_match)).as_chip().set_selected(cx, ai.match_appearance);
    if state.models != status.models || state.models.is_empty() {
        state.models = status.models.clone();
        let mut labels = vec!["Automatic".to_string()];
        labels.extend(state.models.iter().cloned());
        view.drop_down(cx, ids!(ai_model)).set_labels(cx, labels);
    }
    let model_at = state.models.iter().position(|m| *m == ai.model).map_or(0, |at| at + 1);
    view.drop_down(cx, ids!(ai_model)).set_selected_item(cx, model_at);
    view.widget(cx, ids!(upscale)).check_box(cx, ids!(toggle)).set_active(cx, ai.upscale_4k, Animate::No);
    view.label(cx, ids!(upscale.title)).set_text(
        cx,
        if status.upscaler { "Upscale to 4K" } else { "Upscale to 4K (when an upscaler is installed)" },
    );
    view.widget(cx, ids!(lan_hubs)).check_box(cx, ids!(toggle)).set_active(cx, model.settings.privacy_ai.allow_lan_models, Animate::No);
    view.widget(cx, ids!(generate)).set_visible(cx, !generating);
    view.widget(cx, ids!(cancel)).set_visible(cx, generating);
    view.widget(cx, ids!(progress_box)).set_visible(cx, generating);
    view.progress_bar(cx, ids!(progress)).set_value(cx, status.permille as f64 / 1000.0);
    view.label(cx, ids!(stage)).set_text(cx, if generating { &status.stage } else { "" });
    let (schedule, hour, minute) = match ai.schedule {
        AiWallpaperSchedule::Off => (0, 9, 0),
        AiWallpaperSchedule::OnBoot => (1, 9, 0),
        AiWallpaperSchedule::Hourly => (2, 9, 0),
        AiWallpaperSchedule::Daily => (3, 9, 0),
        AiWallpaperSchedule::TimeOfDay { hour, minute } => (4, hour, minute),
    };
    view.drop_down(cx, ids!(schedule)).set_selected_item(cx, schedule);
    view.widget(cx, ids!(schedule_time)).set_visible(cx, schedule == 4);
    view.drop_down(cx, ids!(schedule_hour)).set_labels(cx, (0..24).map(|h| format!("{h:02}")).collect());
    view.drop_down(cx, ids!(schedule_minute)).set_labels(cx, (0..60).map(|m| format!("{m:02}")).collect());
    view.drop_down(cx, ids!(schedule_hour)).set_selected_item(cx, hour as usize);
    view.drop_down(cx, ids!(schedule_minute)).set_selected_item(cx, minute as usize);
    view.widget(cx, ids!(gallery)).set_visible(cx, !status.gallery.is_empty());
    view.widget(cx, ids!(gallery_note)).set_visible(cx, status.gallery.is_empty());

    sync_preview(view, cx, model, hosted_dark);
}

/// The picture the desktop shows for the settings, if any.
fn shown_picture(model: &Model) -> Option<&str> {
    match &model.settings.wallpaper.source {
        WallpaperSource::Image(path) | WallpaperSource::AiGenerated(path) => Some(path),
        WallpaperSource::Theme if !model.ai.theme_picture.is_empty() => Some(&model.ai.theme_picture),
        _ => None,
    }
}

/// Whether a grid tile matches the active desktop picture, including a shipped built-in
/// shown under `Theme` or before background seeding copies it into `pictures_dir`.
pub fn is_shown_tile(model: &Model, path: &str, gallery: bool) -> bool {
    let Some(shown) = shown_picture(model) else {
        return false;
    };
    if shown == path {
        return true;
    }
    if gallery {
        return false;
    }
    let dir = Path::new(&model.ai.pictures_dir);
    let shown_path = Path::new(shown);
    let tile_path = Path::new(path);
    let outside_folder = model.ai.pictures_dir.is_empty() || !shown_path.starts_with(dir);
    let tile_in_folder = !model.ai.pictures_dir.is_empty() && tile_path.starts_with(dir);
    outside_folder && tile_in_folder && shown_path.file_name().is_some() && shown_path.file_name() == tile_path.file_name()
}

fn sync_preview(view: &View, cx: &mut Cx, model: &Model, hosted_dark: bool) {
    let appearance = &model.settings.appearance;
    let wallpaper = &model.settings.wallpaper;
    let style = style_index(&appearance.desktop_sheet, &hosted_sheet());
    let dark = preview_dark(appearance, hosted_dark) && STYLES[style].1 || style == 3;
    let accent = match appearance.accent_color {
        AccentColor::Custom(hex) => rgb(hex),
        accent => rgb(ACCENTS.iter().find(|a| a.0 == accent).map_or(ACCENTS[0].1, |a| a.1)),
    };
    let fill = match (&wallpaper.source, style) {
        (WallpaperSource::Shader(name), _) if name == "terrain" => (rgb(0x3b6b4a), rgb(0x0f2418)),
        (WallpaperSource::Shader(name), _) if name == "crystal" => (rgb(0x6fb7d6), rgb(0x23304f)),
        (WallpaperSource::Shader(name), _) if name == "flow" => (rgb(0xb05ac8), rgb(0x1f2a6b)),
        (WallpaperSource::Shader(_), _) => (rgb(0x111a33), rgb(0x04060d)),
        (_, 1) if dark => (rgb(0x16325c), rgb(0x0a1224)),
        (_, 1) => (rgb(0xa9d1f7), rgb(0x3c7fd0)),
        (_, 2) => (rgb(0x3a6ea5), rgb(0x3a6ea5)),
        (_, 3) => (rgb(0x1a1b26), rgb(0x101014)),
        _ if dark => (rgb(0x34306b), rgb(0x0e1230)),
        _ => (rgb(0xf4c9d8), rgb(0x7f9cf0)),
    };
    let look = PreviewLook { dark, style, accent, top: fill.0, bottom: fill.1, dim: wallpaper.dim_in_dark_mode && dark };
    for id in [ids!(preview_under), ids!(preview_over)] {
        if let Some(mut paint) = view.widget(cx, id).borrow_mut::<PreviewPaint>() {
            paint.look = look;
            paint.draw.redraw(cx);
        }
    }
    let picture = shown_picture(model).map(Path::new).filter(|p| p.is_file());
    view.widget(cx, ids!(preview_picture)).set_visible(cx, picture.is_some());
    if let Some(path) = picture {
        let image = view.image(cx, ids!(preview_picture));
        if let Some(mut inner) = image.borrow_mut() {
            let fit = match wallpaper.fit {
                WallpaperFit::Fill => ImageFit::CropToFill,
                WallpaperFit::Fit => ImageFit::Smallest,
                WallpaperFit::Center => ImageFit::Size,
            };
            inner.set_fit(cx, fit);
        }
        if let Err(error) = image.load_image_file_in_background(cx, path) {
            log!("settings: preview of {} not shown: {error}", path.display());
        }
    }
}

/// Fills one row of a picture list.
pub fn draw_list(view: &View, cx: &mut Cx2d, scope: &mut Scope, list: &mut PortalList, list_uid: WidgetUid, model: &Model, state: &mut PageState) {
    let gallery = view.widget(cx, ids!(gallery)).widget_uid() == list_uid;
    let count = if gallery { model.ai.gallery.len() } else { state.pictures.len() };
    list.set_item_range(cx, 0, count.div_ceil(TILES_PER_ROW));
    while let Some(row) = list.next_visible_item(cx) {
        if row >= count.div_ceil(TILES_PER_ROW) {
            continue;
        }
        let item = list.item(cx, row, id!(Tiles));
        for (column, id) in [ids!(tile_a), ids!(tile_b), ids!(tile_c)].into_iter().enumerate() {
            let tile = item.widget(cx, id);
            let at = row * TILES_PER_ROW + column;
            // An empty place keeps its width, so the pictures of a short row stay as wide as the others.
            for part in [ids!(pick), ids!(buttons)] {
                tile.widget(cx, part).set_visible(cx, at < count);
            }
            if at >= count {
                continue;
            }
            let entry: Option<&GalleryItem> = gallery.then(|| &model.ai.gallery[at]);
            let path = entry.map_or_else(|| state.pictures[at].as_str(), |e| e.path.as_str());
            tile.widget(cx, ids!(shown)).set_visible(cx, is_shown_tile(model, path, gallery));
            if state.asked.get(&tile.widget_uid()).map(String::as_str) != Some(path) {
                state.asked.insert(tile.widget_uid(), path.to_string());
                if let Err(error) = tile.image(cx, ids!(thumb)).load_image_file_in_background(cx, Path::new(path)) {
                    log!("settings: thumbnail of {path} not shown: {error}");
                }
            }
            tile.widget(cx, ids!(favorite)).set_visible(cx, gallery);
            tile.widget(cx, ids!(delete)).set_visible(cx, gallery);
            tile.button(cx, ids!(favorite)).set_text(cx, if entry.is_some_and(|e| e.favorite) { "★" } else { "☆" });
        }
        item.draw_all(cx, scope);
    }
}

fn source_command(model: &mut Model, source: WallpaperSource) -> Out {
    model.settings.wallpaper.source = source.clone();
    Out::Command(OsSettingsCommand::SetWallpaperSource(source))
}

fn wallpaper_patch(model: &Model) -> Out {
    Out::Command(OsSettingsCommand::Patch(OsSettingsPatch {
        wallpaper: Some(model.settings.wallpaper.clone()),
        ..Default::default()
    }))
}

/// The buttons of the tiles of one list: `(index, button)`. A tap on the picture is its `set`.
fn tile_presses(view: &View, cx: &mut Cx, actions: &Actions, list: &[LiveId]) -> Vec<(usize, LiveId)> {
    let mut pressed = Vec::new();
    for (row, item) in view.portal_list(cx, list).items_with_actions(actions).iter() {
        for (column, id) in [ids!(tile_a), ids!(tile_b), ids!(tile_c)].into_iter().enumerate() {
            let tile = item.widget(cx, id);
            if tile.view(cx, ids!(pick)).finger_up(actions).is_some_and(|up| up.is_over && up.was_tap()) {
                pressed.push((row * TILES_PER_ROW + column, id!(set)));
            }
            for button in [id!(set), id!(favorite), id!(delete)] {
                if tile.button(cx, &[button]).clicked(actions) {
                    pressed.push((row * TILES_PER_ROW + column, button));
                }
            }
        }
    }
    pressed
}

pub fn actions(view: &View, cx: &mut Cx, actions: &Actions, model: &mut Model, state: &mut PageState) -> Vec<Out> {
    let mut out = Vec::new();

    if let Some(&(id, _)) = view.segmented_control(cx, ids!(desktop_style)).selected(actions).and_then(|at| STYLES.get(at)) {
        model.settings.appearance.desktop_sheet = id.to_string();
        out.push(Out::Command(OsSettingsCommand::SetDesktopSheet(id.to_string())));
    }
    if let Some(&mode) = view.segmented_control(cx, ids!(theme_mode)).selected(actions).and_then(|at| MODES.get(at)) {
        model.settings.appearance.theme_mode = mode;
        out.push(Out::Command(OsSettingsCommand::SetThemeMode(mode)));
    }
    for (id, (accent, _)) in accent_ids().into_iter().zip(ACCENTS) {
        if view.widget(cx, &[id]).as_view().finger_up(actions).is_some_and(|e| e.is_over) {
            model.settings.appearance.accent_color = accent;
            out.push(Out::Command(OsSettingsCommand::SetAccent(accent)));
        }
    }

    if let Some(&tab) = view.segmented_control(cx, ids!(source)).selected(actions).and_then(|at| SourceTab::ALL.get(at)) {
        state.tab = Some(tab);
        match tab {
            SourceTab::Theme => out.push(source_command(model, WallpaperSource::Theme)),
            SourceTab::Gradient => out.push(source_command(model, WallpaperSource::StyleGradient)),
            SourceTab::Ai => out.push(Out::Ai(AiAction::Refresh)),
            SourceTab::Image => rescan(state, model),
            SourceTab::Shader => {}
        }
    }
    if let Some(&name) = view.segmented_control(cx, ids!(shader)).selected(actions).and_then(|at| SHADERS.get(at)) {
        out.push(source_command(model, WallpaperSource::Shader(name.to_string())));
    }
    if let Some(&fit) = view.segmented_control(cx, ids!(fit)).selected(actions).and_then(|at| FITS.get(at)) {
        model.settings.wallpaper.fit = fit;
        out.push(wallpaper_patch(model));
    }
    if let Some(on) = view.widget(cx, ids!(dim)).check_box(cx, ids!(toggle)).changed(actions) {
        model.settings.wallpaper.dim_in_dark_mode = on;
        out.push(wallpaper_patch(model));
    }

    if view.button(cx, ids!(choose)).clicked(actions) {
        cx.open_select_file_dialog(
            FileDialog::new()
                .set_id(IMPORT_DIALOG)
                .set_title("Add a wallpaper".to_string())
                .set_multiple(true)
                .add_filter("Pictures".to_string(), vec!["png".into(), "jpg".into(), "jpeg".into(), "webp".into()]),
        );
    }
    for action in actions {
        if let Some(FileDialogAction::FileSelected { id, paths }) = action.downcast_ref::<FileDialogAction>() {
            if *id == IMPORT_DIALOG {
                import(cx, state, model, paths.clone());
            }
        }
    }
    for (at, button) in tile_presses(view, cx, actions, ids!(pictures)) {
        if let (Some(path), true) = (state.pictures.get(at).cloned(), button == id!(set)) {
            out.push(source_command(model, WallpaperSource::Image(path)));
        }
    }
    for (at, button) in tile_presses(view, cx, actions, ids!(gallery)) {
        let Some(item) = model.ai.gallery.get(at).cloned() else { continue };
        if button == id!(set) {
            out.push(source_command(model, WallpaperSource::AiGenerated(item.path)));
        } else if button == id!(favorite) {
            out.push(Out::Ai(AiAction::Favorite { path: item.path, on: !item.favorite }));
        } else {
            out.push(Out::Ai(AiAction::Delete { path: item.path }));
        }
    }

    // What the AI is asked to make. The prompt is sent when it is committed,
    // not per key: every change is written to disk.
    let mut changed = false;
    let typed = view.text_input(cx, ids!(prompt));
    if let Some((text, _)) = typed.returned(actions) {
        changed |= text != model.settings.wallpaper.ai.prompt;
        model.settings.wallpaper.ai.prompt = text;
    }
    for (id, preset) in styles() {
        if view.widget(cx, &[id]).as_chip().clicked(actions) {
            model.settings.wallpaper.ai.style_preset = preset;
            changed = true;
        }
    }
    let ai = &mut model.settings.wallpaper.ai;
    if view.widget(cx, ids!(style_match)).as_chip().clicked(actions) {
        ai.match_appearance = !ai.match_appearance;
        changed = true;
    }
    if let Some(at) = view.drop_down(cx, ids!(ai_model)).changed(actions) {
        ai.model = at.checked_sub(1).and_then(|at| state.models.get(at)).cloned().unwrap_or_default();
        changed = true;
    }
    if let Some(on) = view.widget(cx, ids!(upscale)).check_box(cx, ids!(toggle)).changed(actions) {
        ai.upscale_4k = on;
        changed = true;
    }
    let (hour, minute) = match ai.schedule {
        AiWallpaperSchedule::TimeOfDay { hour, minute } => (hour, minute),
        _ => (9, 0),
    };
    let mut schedule = None;
    if let Some(at) = view.drop_down(cx, ids!(schedule)).changed(actions) {
        schedule = Some(match at {
            1 => AiWallpaperSchedule::OnBoot,
            2 => AiWallpaperSchedule::Hourly,
            3 => AiWallpaperSchedule::Daily,
            4 => AiWallpaperSchedule::TimeOfDay { hour, minute },
            _ => AiWallpaperSchedule::Off,
        });
    }
    if let Some(at) = view.drop_down(cx, ids!(schedule_hour)).changed(actions) {
        schedule = Some(AiWallpaperSchedule::TimeOfDay { hour: at.min(23) as u8, minute });
    }
    if let Some(at) = view.drop_down(cx, ids!(schedule_minute)).changed(actions) {
        schedule = Some(AiWallpaperSchedule::TimeOfDay { hour, minute: at.min(59) as u8 });
    }
    if let Some(schedule) = schedule {
        ai.schedule = schedule;
        ai.enabled = schedule != AiWallpaperSchedule::Off;
        changed = true;
    }
    if let Some(on) = view.widget(cx, ids!(lan_hubs)).check_box(cx, ids!(toggle)).changed(actions) {
        model.settings.privacy_ai.allow_lan_models = on;
        out.push(Out::Command(OsSettingsCommand::Patch(OsSettingsPatch {
            privacy_ai: Some(model.settings.privacy_ai.clone()),
            ..Default::default()
        })));
    }
    let generate = view.button(cx, ids!(generate)).clicked(actions);
    if generate {
        let text = typed.text();
        changed |= text != ai.prompt;
        ai.prompt = text;
    }
    if changed {
        out.push(wallpaper_patch(model));
    }
    if generate {
        out.push(Out::Ai(AiAction::Generate));
    }
    if view.button(cx, ids!(cancel)).clicked(actions) {
        out.push(Out::Ai(AiAction::Cancel));
    }
    out
}

/// The drop card's rect takes pictures dragged from outside. Returns the
/// pictures let go on it.
pub fn drop_on(view: &View, cx: &mut Cx, event: &Event) -> Option<Vec<PathBuf>> {
    if !matches!(event, Event::Drag(_) | Event::Drop(_) | Event::DragEnd) {
        return None;
    }
    let hot = view.widget(cx, ids!(drop_hot));
    let card = view.widget(cx, ids!(tab_image));
    let pictures = |items: &[DragItem]| -> Vec<PathBuf> {
        items
            .iter()
            .filter_map(|item| match item {
                DragItem::FilePath { path, .. } => Some(PathBuf::from(path)),
                _ => None,
            })
            .filter(|path| is_picture(path))
            .collect()
    };
    let area = card.area();
    match event.drag_hits(cx, area) {
        DragHit::Drag(drag) => {
            let accept = !pictures(&drag.items).is_empty();
            if let Ok(mut response) = drag.response.lock() {
                *response = if accept { DragResponse::Copy } else { DragResponse::None };
            }
            hot.set_visible(cx, accept);
            None
        }
        DragHit::Drop(drop) => {
            hot.set_visible(cx, false);
            Some(pictures(&drop.items)).filter(|p| !p.is_empty())
        }
        _ => {
            if matches!(event, Event::DragEnd) || !matches!(event, Event::Drag(e) if area.rect(cx).contains(e.abs)) {
                hot.set_visible(cx, false);
            }
            None
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawPreview {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
    #[live]
    color2: Vec4f,
    #[live]
    radius: f32,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct PreviewLook {
    dark: bool,
    /// Index into the desktop styles.
    style: usize,
    accent: Vec4f,
    top: Vec4f,
    bottom: Vec4f,
    dim: bool,
}

/// The miniature desktop: the ground under the picture (`layer: 0`), or the
/// bar, a window and the shelf over it (`layer: 1`).
#[derive(Script, ScriptHook, Widget)]
pub struct PreviewPaint {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw: DrawPreview,
    #[live]
    layer: f64,
    #[rust]
    pub look: PreviewLook,
}

impl PreviewPaint {
    fn quad(&mut self, cx: &mut Cx2d, x: f64, y: f64, w: f64, h: f64, radius: f32, color: Vec4f, color2: Vec4f) {
        self.draw.color = color;
        self.draw.color2 = color2;
        self.draw.radius = radius;
        self.draw.draw_abs(cx, Rect { pos: dvec2(x, y), size: dvec2(w, h) });
    }

    fn flat(&mut self, cx: &mut Cx2d, x: f64, y: f64, w: f64, h: f64, radius: f32, color: Vec4f) {
        self.quad(cx, x, y, w, h, radius, color, color);
    }
}

impl Widget for PreviewPaint {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        let look = self.look;
        let (x, y, w, h) = (rect.pos.x, rect.pos.y, rect.size.x, rect.size.y);
        if self.layer < 0.5 {
            self.quad(cx, x, y, w, h, 8.0, look.top, look.bottom);
            return DrawStep::done();
        }
        if look.dim {
            self.flat(cx, x, y, w, h, 8.0, vec4(0.0, 0.0, 0.0, 0.35));
        }
        let (panel, ink) = if look.dark {
            (vec4(0.11, 0.11, 0.13, 0.86), vec4(1.0, 1.0, 1.0, 0.55))
        } else {
            (vec4(0.96, 0.96, 0.98, 0.86), vec4(0.0, 0.0, 0.0, 0.45))
        };
        let (bar_h, radius) = match look.style {
            0 => (10.0, 6.0),
            1 => (0.0, 5.0),
            2 => (0.0, 0.0),
            _ => (10.0, 0.0),
        };
        if bar_h > 0.0 {
            self.flat(cx, x, y, w, bar_h, 0.0, panel);
            self.flat(cx, x + 8.0, y + 3.0, 26.0, 4.0, 2.0, ink);
            self.flat(cx, x + w - 34.0, y + 3.0, 26.0, 4.0, 2.0, ink);
        }
        // a window with an accent button
        let (wx, wy, ww, wh) = (x + w * 0.22, y + h * 0.22, w * 0.46, h * 0.48);
        self.flat(cx, wx, wy, ww, wh, radius, panel);
        match look.style {
            0 => {
                for (i, c) in [0xff5f57u32, 0xfebc2e, 0x28c840].into_iter().enumerate() {
                    self.flat(cx, wx + 6.0 + i as f64 * 9.0, wy + 5.0, 6.0, 6.0, 3.0, rgb(c));
                }
            }
            2 => self.flat(cx, wx + 2.0, wy + 2.0, ww - 4.0, 10.0, 0.0, rgb(0x0a246a)),
            _ => self.flat(cx, wx + ww - 24.0, wy + 6.0, 18.0, 3.0, 1.0, ink),
        }
        self.flat(cx, wx + 10.0, wy + 22.0, ww * 0.6, 4.0, 2.0, ink);
        self.flat(cx, wx + 10.0, wy + 31.0, ww * 0.42, 4.0, 2.0, ink);
        self.flat(cx, wx + ww - 46.0, wy + wh - 18.0, 36.0, 11.0, radius.min(5.0), look.accent);
        match look.style {
            0 => {
                let dock = 9.0 * 17.0 + 6.0;
                let dx = x + (w - dock) * 0.5;
                self.flat(cx, dx, y + h - 24.0, dock, 20.0, 7.0, panel);
                for i in 0..9 {
                    let shade = if i == 0 { look.accent } else { ink };
                    self.flat(cx, dx + 5.0 + i as f64 * 17.0, y + h - 20.0, 12.0, 12.0, 3.0, shade);
                }
            }
            1 | 2 => {
                self.flat(cx, x, y + h - 16.0, w, 16.0, 0.0, panel);
                let start = if look.style == 1 { x + w * 0.5 - 45.0 } else { x + 4.0 };
                self.flat(cx, start, y + h - 13.0, if look.style == 2 { 34.0 } else { 10.0 }, 10.0, 2.0, look.accent);
                for i in 0..5 {
                    let left = if look.style == 2 { x + 44.0 } else { start + 16.0 };
                    self.flat(cx, left + i as f64 * 16.0, y + h - 13.0, 10.0, 10.0, 2.0, ink);
                }
                self.flat(cx, x + w - 34.0, y + h - 10.0, 26.0, 4.0, 2.0, ink);
            }
            _ => {}
        }
        DrawStep::done()
    }
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    set_type_default() do #(DrawPreview::script_shader(vm)){
        ..mod.draw.DrawQuad
        color: #000
        color2: #000
        radius: 0.0
        pixel: fn(){
            // `Sdf2d.box` filled, written out for an upright quad.
            let half = self.rect_size * 0.5
            let k = min(max(self.radius, 0.5), min(half.x, half.y))
            let q = abs(self.pos * self.rect_size - half) - half + k
            let d = min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0, 0.0))) - k
            return Pal.premul(mix(self.color, self.color2, self.pos.y)) * clamp(-0.70710678 * d * self.draw_pass.dpi_factor, 0.0, 1.0)
        }
    }
    mod.widgets.PreviewPaintBase = #(PreviewPaint::register_widget(vm))
    mod.widgets.PreviewPaint = set_type_default() do mod.widgets.PreviewPaintBase{width: Fill height: Fill}

    let Swatch = View{
        width: 26 height: 26
        flow: Overlay
        align: Align{x: 0.5 y: 0.5}
        cursor: MouseCursor.Hand
        ring := RoundedView{
            visible: false
            width: 24 height: 24
            draw_bg +: {color: #0000 border_radius: 12.0 border_size: 1.5 border_color: theme.color_text}
        }
        dot := RoundedView{
            width: 16 height: 16
            draw_bg +: {border_radius: 8.0}
        }
    }

    let Tile = View{
        width: Fill height: Fit
        flow: Down spacing: 4
        pick := View{
            width: Fill height: 84 flow: Overlay
            cursor: MouseCursor.Hand
            thumb := Image{width: Fill height: Fill fit: ImageFit.CropToFill}
            shown := RoundedView{
                visible: false width: Fill height: Fill
                draw_bg +: {color: #0000 border_radius: 4.0 border_size: 2.0 border_color: theme.color_focus}
            }
        }
        buttons := View{
            width: Fill height: Fit flow: Right align: Align{y: 0.5} spacing: 4
            set := ButtonFlat{text: "Set"}
            favorite := ButtonFlat{text: "☆"}
            View{width: Fill height: 1}
            delete := ButtonFlat{text: "Delete"}
        }
    }

    let TileList = PortalList{
        width: Fill height: 250
        Tiles := View{
            width: Fill height: Fit flow: Right spacing: 10
            padding: Inset{left: 14 right: 14 top: 6 bottom: 6}
            tile_a := Tile{}
            tile_b := Tile{}
            tile_c := Tile{}
        }
    }

    mod.widgets.WallpaperPage = View{
        width: Fill height: Fit
        flow: Down spacing: 8

        card_preview := SettingsCard{
            padding: 8
            View{
                width: Fill height: 156
                flow: Overlay
                preview_under := PreviewPaint{layer: 0}
                preview_picture := Image{width: Fill height: Fill fit: ImageFit.CropToFill visible: false}
                preview_over := PreviewPaint{layer: 1}
            }
        }

        card_appearance_heading := SettingsHeading{text: "Appearance"}
        card_appearance := SettingsCard{
            SettingsRow{
                flow: Right{wrap: true} wrap_spacing: 6
                SettingsText{width: Fit text: "Desktop Style"}
                View{width: Fill height: 1}
                desktop_style := SegmentedControl{options: ["macOS" "Windows 11" "Windows 2000" "Omarchy"]}
            }
            SettingsRule{}
            SettingsRow{
                SettingsText{text: "Appearance"}
                theme_mode := SegmentedControl{options: ["Light" "Dark" "Auto"]}
            }
            SettingsRule{}
            SettingsRow{
                SettingsText{text: "Accent color"}
                View{
                    width: Fit height: Fit flow: Right spacing: 2 align: Align{y: 0.5}
                    accent_blue := Swatch{dot.draw_bg.color: #x0a84ff}
                    accent_purple := Swatch{dot.draw_bg.color: #xbf5af2}
                    accent_pink := Swatch{dot.draw_bg.color: #xff375f}
                    accent_red := Swatch{dot.draw_bg.color: #xff453a}
                    accent_orange := Swatch{dot.draw_bg.color: #xff9f0a}
                    accent_yellow := Swatch{dot.draw_bg.color: #xffd60a}
                    accent_green := Swatch{dot.draw_bg.color: #x32d74b}
                    accent_graphite := Swatch{dot.draw_bg.color: #x8e8e93}
                }
            }
        }

        card_wallpaper_heading := SettingsHeading{text: "Wallpaper"}
        card_wallpaper := SettingsCard{
            SettingsRow{
                flow: Right{wrap: true} wrap_spacing: 6
                SettingsText{width: Fit text: "Source"}
                View{width: Fill height: 1}
                source := SegmentedControl{options: ["Theme" "Gradient" "Shader" "Image" "AI Generated"]}
            }
            SettingsRule{}
            SettingsRow{
                SettingsText{text: "Fit mode"}
                fit := SegmentedControl{options: ["Fill" "Fit" "Center"]}
            }
            SettingsRule{}
            dim := SettingsSwitchRow{title.text: "Dim in Dark Mode"}

            tab_shader := View{
                visible: false width: Fill height: Fit flow: Down
                SettingsRule{}
                SettingsRow{
                    SettingsText{text: "Moving background"}
                    shader := SegmentedControl{options: ["Starfield" "Terrain" "Crystal" "Flow"]}
                }
            }

            tab_image := View{
                visible: false width: Fill height: Fit flow: Overlay
                View{
                    width: Fill height: Fit flow: Down
                    SettingsRule{}
                    SettingsRow{
                        pictures_note := SettingsNote{}
                        choose := Button{text: "Choose…"}
                    }
                    pictures := TileList{height: 200}
                }
                drop_hot := RoundedView{
                    visible: false width: Fill height: Fill
                    draw_bg +: {color: #0000 border_radius: 10.0 border_size: 2.0 border_color: theme.color_focus}
                }
            }

            tab_ai := View{
                visible: false width: Fill height: Fit flow: Down
                SettingsRule{}
                ai_banner := View{
                    visible: false width: Fill height: Fit
                    padding: Inset{left: 14 right: 14 top: 8 bottom: 2}
                    RoundedView{
                        width: Fill height: Fit flow: Right align: Align{y: 0.5} padding: 10
                        draw_bg +: {color: theme.color_surface_container border_radius: 8.0 border_size: 1.0 border_color: #xd9822b}
                        ai_banner_text := SettingsText{}
                    }
                }
                SettingsRow{
                    prompt := TextInput{width: Fill empty_text: "Describe the wallpaper"}
                }
                SettingsRow{
                    flow: Right{wrap: true} spacing: 6 wrap_spacing: 6
                    style_minimal := Chip{selectable: true text: "Minimal"}
                    style_landscape := Chip{selectable: true text: "Landscape"}
                    style_abstract := Chip{selectable: true text: "Abstract"}
                    style_architectural := Chip{selectable: true text: "Architectural"}
                    style_nebula := Chip{selectable: true text: "Nebula"}
                    style_isometric := Chip{selectable: true text: "Isometric"}
                    style_custom := Chip{selectable: true text: "Prompt only"}
                    style_match := Chip{selectable: true text: "Match Appearance"}
                }
                SettingsRule{}
                SettingsRow{
                    SettingsText{text: "Model"}
                    ai_model := DropDown{width: 220 labels: ["Automatic"]}
                }
                SettingsRule{}
                upscale := SettingsSwitchRow{title.text: "Upscale to 4K"}
                SettingsRule{}
                lan_hubs := SettingsSwitchRow{title.text: "Use AI Hubs on the local network"}
                SettingsRule{}
                SettingsRow{
                    generate := Button{text: "Generate"}
                    cancel := Button{text: "Cancel" visible: false}
                    progress_box := View{
                        visible: false width: Fill height: Fit
                        progress := ProgressBar{width: Fill}
                    }
                    stage := SettingsNote{width: Fit}
                }
                SettingsRule{}
                SettingsRow{
                    SettingsText{text: "Schedule"}
                    schedule_time := View{
                        visible: false width: Fit height: Fit flow: Right spacing: 4 align: Align{y: 0.5}
                        schedule_hour := DropDown{width: 62 labels: ["09"]}
                        SettingsText{width: Fit text: ":"}
                        schedule_minute := DropDown{width: 62 labels: ["00"]}
                    }
                    schedule := DropDown{width: 140 labels: ["Off" "On Boot" "Hourly" "Daily" "Time of Day"]}
                }
                SettingsRule{}
                gallery_note := SettingsRow{SettingsNote{text: "Wallpapers you generate are kept here."}}
                gallery := TileList{}
            }
        }
    }
}
