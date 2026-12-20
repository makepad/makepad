use crate::*;
use makepad_ai_services::pictures::{RgbaPicture, encode_png};
use makepad_web_paint::{self as paint, software::{self, SoftwareResources}};
use std::sync::Arc;
use wt::{Point, Rect};

#[derive(Clone, Debug)]
pub struct ScreenshotOptions {
    pub crop: Option<wt::AiLocator>,
    pub full_page: bool,
    pub som: bool,
    pub interactive_only: bool,
    pub contrast: bool,
    pub max_pixels: usize,
    pub max_bytes: usize,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            crop: None, full_page: false, som: false, interactive_only: true, contrast: false,
            max_pixels: software::MAX_RASTER_PIXELS,
            max_bytes: makepad_ai_services::wire::MAX_RESULT_IMAGE_BYTES,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Contrast {
    pub tag: String,
    /// Highest WCAG ratio of painted text to its actual backdrop. Partial
    /// glyph coverage can reduce it. A ratio of 1 means no visible ink.
    pub ratio: f64,
}

#[derive(Debug)]
pub struct Screenshot {
    pub picture: RgbaPicture,
    pub png: Vec<u8>,
    pub contrast: Vec<Contrast>,
}

fn luminance(rgb: &[u8]) -> f64 {
    let channel = |x: u8| {
        let c = f64::from(x) / 255.;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * channel(rgb[0]) + 0.7152 * channel(rgb[1]) + 0.0722 * channel(rgb[2])
}

fn contrast(picture: &RgbaPicture, background: &[u8], r: Rect) -> f64 {
    let mut ratio = 1.0f64;
    for y in r.y as u32..(r.bottom().ceil() as u32).min(picture.height) {
        for x in r.x as u32..(r.right().ceil() as u32).min(picture.width) {
            let at = (y * picture.width + x) as usize * 4;
            if picture.rgba[at..at + 3] == background[at..at + 3] { continue; }
            let ink = luminance(&picture.rgba[at..]);
            let paper = luminance(&background[at..]);
            ratio = ratio.max((ink.max(paper) + 0.05) / (ink.min(paper) + 0.05));
        }
    }
    ratio
}

fn region(picture: &RgbaPicture, x: u32, y: u32, width: u32, height: u32) -> RgbaPicture {
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for row in y..y + height {
        let at = (row as usize * picture.width as usize + x as usize) * 4;
        rgba.extend_from_slice(&picture.rgba[at..at + width as usize * 4]);
    }
    RgbaPicture { width, height, rgba }
}

fn pixels(width: u32, height: u32) -> Result<usize, Error> {
    (width as usize).checked_mul(height as usize).filter(|n| *n <= isize::MAX as usize / 4 && *n > 0)
        .ok_or(Error::Invalid("invalid capture dimensions"))
}

impl<H: BrowserHost> AgentEngine<H> {
    fn viewport(&self, t: &TargetAddress, options: &ScreenshotOptions) -> Result<(RgbaPicture, Vec<Contrast>), Error> {
        let views = self.views(t, true)?;
        let mut resources = SoftwareResources::default();
        let mut backgrounds = SoftwareResources::default();
        for (index, view) in views.iter().enumerate().rev() {
            let commit = &view.commit;
            if [commit.viewport.width, commit.viewport.height].iter().any(|&v| v > software::MAX_RASTER_DIM as f32) {
                return Err(Error::Unavailable("viewport exceeds the software raster dimensions"));
            }
            let mut list = commit.display_list.clone();
            if commit.can_shift_scroll {
                paint::shift_display_list_root_scroll(Arc::make_mut(&mut list), &commit.shift_plan, 0, commit.scroll_offset, 1.);
            }
            for &(i, opacity) in &commit.opacity {
                if let Some(wt::DisplayItem::PushOpacity(value)) = Arc::make_mut(&mut list).items.get_mut(i) {
                    *value = opacity;
                }
            }
            // A second pass without text isolates actual glyphs from borders,
            // shadows and gradients. Keep the same transform and clip stack.
            let background = options.contrast.then(|| {
                let mut bare = (*list).clone();
                for item in &mut bare.items {
                    match item {
                        wt::DisplayItem::TextRun { color, .. } => *color = wt::Color::TRANSPARENT,
                        wt::DisplayItem::FormControl(c) => c.ink = wt::Color::TRANSPARENT,
                        _ => {}
                    }
                }
                if index == 0 { software::rasterize_display_list(&bare, &backgrounds) }
                else { software::rasterize_surface(&bare, &backgrounds) }
            });
            if index != 0 {
                let frame = software::rasterize_surface(&list, &resources);
                resources.surfaces.insert(commit.surface_id, Arc::new(frame));
                if let Some(bare) = background { backgrounds.surfaces.insert(commit.surface_id, Arc::new(bare)); }
                continue;
            }
            let raster = software::rasterize_display_list(&list, &resources);
            let mut picture = RgbaPicture { width: raster.width, height: raster.height, rgba: raster.rgba };
            let mut audit = Vec::new();
            if options.som || options.contrast {
                let mut badges = Vec::new();
                for (i, view) in views.iter().enumerate() {
                    let mut snap = self.host.a11y_snapshot(t.context_id, t.tab_id, view.target.frame_id,
                        wt::WebA11yFilter { interactive_only: options.interactive_only, viewport_only: true, ..Default::default() })?;
                    snap.viewport = commit.viewport;
                    snap.nodes.retain_mut(|node| snapshot::project(&views, i, node));
                    if let Some(bare) = &background {
                        for node in &snap.nodes {
                            let Some(id) = node.ref_id else { continue };
                            audit.push(Contrast { tag: format!("f{}:e{}", view.prefix, id.0),
                                ratio: contrast(&picture, &bare.rgba, node.clipped_bounds) });
                        }
                    }
                    if options.som {
                        mcp::append_badges(&mut badges, &snap, picture.width, picture.height, options.interactive_only, Some(view.prefix));
                    }
                }
                mcp::paint_badges(&mut picture, &badges);
            }
            if let Some(root) = &options.crop {
                let snap = self.host.a11y_snapshot(t.context_id, t.tab_id, t.frame_id,
                    wt::WebA11yFilter { root: Some(root.clone()), ..Default::default() })?;
                let node = snap.nodes.first().ok_or(Error::Invalid("crop element missing"))?;
                let r = snapshot::clip(node.clipped_bounds, commit.clip_rect);
                if r.width <= 0. || r.height <= 0. { return Err(Error::Invalid("empty crop")); }
                let (x, y) = (r.x as u32, r.y as u32);
                let right = (r.right().ceil() as u32).min(picture.width);
                let bottom = (r.bottom().ceil() as u32).min(picture.height);
                if x >= right || y >= bottom { return Err(Error::Invalid("empty crop")); }
                picture = region(&picture, x, y, right - x, bottom - y);
            }
            self.validate_frames(t, views.iter().map(|v| &v.target))?;
            return Ok((picture, audit));
        }
        Err(Error::Stale)
    }

    fn scroll_for_capture(&self, t: &TargetAddress, position: Point) -> Result<Point, Error> {
        self.validate(t)?;
        let (ctx, tab, frame) = (t.context_id, t.tab_id, t.frame_id);
        let at = self.host.a11y_page_state(ctx, tab, frame)?.scroll;
        if at != position {
            let action = wt::AiBrowserAction::ScrollBy { target: None, dx: position.x - at.x, dy: position.y - at.y };
            let grant = self.host.a11y_grant(ctx, tab, frame, std::slice::from_ref(&action))?
                .pop().and_then(Result::ok).ok_or(Error::Denied)?;
            if grant.scope.context_id != u128::from(ctx.0) || grant.scope.tab_id != tab.0
                || grant.doc_incarnation != t.doc_incarnation.0 || grant.action != action { return Err(Error::Denied); }
            t.session_id.0.policy.check(&grant.url)?;
            self.host.a11y_execute_granted(ctx, tab, frame, &grant)?.map_err(|_| Error::Stale)?;
            self.host.a11y_settle_status(ctx, tab, frame)?;
        }
        Ok(self.host.latest_frame(ctx, tab, frame)?.ok_or(Error::Stale)?.scroll_offset)
    }

    /// The final viewport can overlap the preceding one. Copy only new pixels
    /// and restore scroll even when rendering or the consumer fails.
    fn walk_page(&self, t: &TargetAddress, options: &ScreenshotOptions,
        mut emit: impl FnMut(u32, u32, RgbaPicture, Vec<Contrast>) -> Result<(), Error>) -> Result<(), Error>
    {
        if !options.full_page {
            let (picture, audit) = self.viewport(t, options)?;
            return emit(0, 0, picture, audit);
        }
        if options.crop.is_some() { return Err(Error::Invalid("full page and crop are mutually exclusive")); }
        let _guard = self.begin(t)?;
        self.validate(t)?;
        let state = self.host.a11y_page_state(t.context_id, t.tab_id, t.frame_id)?;
        let origin = self.host.latest_frame(t.context_id, t.tab_id, t.frame_id)?.ok_or(Error::Stale)?.min_scroll;
        let width = state.content_size.width.max(state.viewport.width).ceil() as u32;
        let height = state.content_size.height.max(state.viewport.height).ceil() as u32;
        let mut draw = || {
            let mut y = 0;
            while y < height {
                let mut x = 0;
                let mut rows = height - y;
                while x < width {
                    let at = self.scroll_for_capture(t, Point::new(origin.x + x as f32, origin.y + y as f32))?;
                    let (tile, audit) = self.viewport(t, options)?;
                    let dx = x.saturating_sub((at.x - origin.x).round() as u32);
                    let dy = y.saturating_sub((at.y - origin.y).round() as u32);
                    if dx >= tile.width || dy >= tile.height { return Err(Error::Unavailable("page stopped scrolling")); }
                    let cols = (width - x).min(tile.width - dx);
                    rows = rows.min(tile.height - dy);
                    emit(x, y, region(&tile, dx, dy, cols, rows), audit)?;
                    x += cols;
                }
                y += rows;
            }
            Ok(())
        };
        let result = draw();
        self.scroll_for_capture(t, state.scroll)?;
        result
    }

    /// Streams independent PNG tiles if a single image exceeds the caller's
    /// budget. No full-page framebuffer is allocated on this path.
    pub fn screenshot_tiles(&self, t: &TargetAddress, options: &ScreenshotOptions,
        mut emit: impl FnMut(u32, u32, Screenshot) -> Result<(), Error>) -> Result<(), Error>
    {
        self.walk_page(t, options, |x, y, picture, audit| {
            let mut pending = vec![(x, y, picture)];
            while let Some((x, y, picture)) = pending.pop() {
                let (w, h) = (picture.width, picture.height);
                let mut minimum = 1;
                if pixels(w, h)? <= options.max_pixels {
                    let png = encode_png(&picture).map_err(Error::Encoding)?;
                    if png.len() <= options.max_bytes {
                        emit(x, y, Screenshot { png, picture, contrast: audit.clone() })?;
                        continue;
                    }
                    minimum = png.len();
                }
                if w == 1 && h == 1 { return Err(Error::Budget { minimum }); }
                if w > h {
                    pending.push((x + w / 2, y, region(&picture, w / 2, 0, w - w / 2, h)));
                    pending.push((x, y, region(&picture, 0, 0, w / 2, h)));
                } else {
                    pending.push((x, y + h / 2, region(&picture, 0, h / 2, w, h - h / 2)));
                    pending.push((x, y, region(&picture, 0, 0, w, h / 2)));
                }
            }
            Ok(())
        })
    }

    pub fn screenshot(&self, t: &TargetAddress, options: &ScreenshotOptions) -> Result<Screenshot, Error> {
        let (picture, contrast) = if options.full_page {
            self.validate(t)?;
            let state = self.host.a11y_page_state(t.context_id, t.tab_id, t.frame_id)?;
            let width = state.content_size.width.max(state.viewport.width).ceil() as u32;
            let height = state.content_size.height.max(state.viewport.height).ceil() as u32;
            let size = pixels(width, height)?;
            if size > options.max_pixels { return Err(Error::Budget { minimum: size }); }
            let mut rgba = Vec::new();
            rgba.try_reserve_exact(size * 4).map_err(|_| Error::Budget { minimum: size * 4 })?;
            rgba.resize(size * 4, 0);
            let mut contrast = Vec::new();
            self.walk_page(t, options, |x, y, tile, audit| {
                if x + tile.width > width || y + tile.height > height { return Err(Error::Stale); }
                for (row, src) in tile.rgba.chunks_exact(tile.width as usize * 4).enumerate() {
                    let start = ((y as usize + row) * width as usize + x as usize) * 4;
                    rgba[start..start + src.len()].copy_from_slice(src);
                }
                contrast.extend(audit);
                Ok(())
            })?;
            (RgbaPicture { width, height, rgba }, contrast)
        } else {
            self.viewport(t, options)?
        };
        let size = pixels(picture.width, picture.height)?;
        if size > options.max_pixels { return Err(Error::Budget { minimum: size }); }
        let png = encode_png(&picture).map_err(Error::Encoding)?;
        if png.len() > options.max_bytes { return Err(Error::Budget { minimum: png.len() }); }
        Ok(Screenshot { picture, png, contrast })
    }
}
