#![forbid(unsafe_code)]
//! Paint images (CSS Painting API 1 §5): the painters a document has registered, what each box
//! gives them, and the pictures they drew.
//!
//! A box is laid out with a used style. There each `paint()` becomes an index into the images
//! named so far, an image being a painter with its [`Inputs`]: boxes whose inputs are equal share
//! it, and a box whose inputs change is laid out with another. Once the display list of a frame
//! is built, [`draw`] calls the painter for every image shown at a size it has no picture for and
//! puts the picture where the index was. A page that names no paint image pays one relaxed load
//! per box laid out and per frame.
use crate::js_host::WebHost;
use crate::paint_worklet_css as css;
use crate::session::Events;
use crate::tree_build::{ImageState, Pictures};
use crate::{ResourceOp, RuntimeEvent};
use makepad_web_css::tokenizer::serialize;
use makepad_web_css::{parse_syntax, BackgroundImage, BoxStyle, ComputedStyle, PropId, PropertyRule, StyleEngine, ViewportCtx};
use makepad_web_dom::NodeId;
use makepad_web_types::{DisplayItem, FillImageData, ImageHandle, PictureRef, Rect, Size};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;

/// What `registerPaint()` took from a paint class (§3.2).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Definition {
    pub name: String,
    pub properties: Vec<String>,
    /// The syntax of each argument.
    pub arguments: Vec<String>,
    pub alpha: bool,
}

struct Painter {
    id: u64,
    definition: Definition,
    /// Holds each argument's syntax as that of the custom property [`argument_name`].
    arguments: StyleEngine,
}

fn argument_name(i: usize) -> String { format!("--ua-paint-{i}") }

/// A computed value a painter reads.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Value {
    pub text: String,
    /// How a value with a registered syntax is listed (`typed_om::listing`).
    pub listing: Option<&'static str>,
    /// The loaded pictures its `url()`s name, by their entries of [`Pictures::states`].
    pub pictures: Vec<(String, usize)>,
}

/// A painter and what one box gives it: equal inputs draw the same picture at the same size.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Inputs {
    pub doc: NodeId,
    painter: u64,
    pub name: String,
    pub properties: Vec<(String, Value)>,
    pub arguments: Vec<Value>,
}

/// A picture's image, its size in device pixels, and the bits of their density.
type PictureKey = (Rc<Inputs>, [u32; 3]);

struct Picture {
    /// `None` for an invalid image.
    handle: Option<ImageHandle>,
    /// The last [`State::frame`] that showed it.
    seen: u64,
}

/// The images named before any are forgotten.
const FIRST_LIMIT: usize = 1024;

#[derive(Default)]
struct State {
    painters: HashMap<NodeId, HashMap<String, Rc<Painter>>>,
    registered: u64,
    /// The document whose boxes are being built, its viewport, and how the registered custom
    /// properties its painters read are listed.
    doc: Option<NodeId>,
    viewport: ViewportCtx,
    listings: HashMap<String, &'static str>,
    /// The images used styles name, from index `first` on.
    images: Vec<Rc<Inputs>>,
    first: u32,
    by_inputs: HashMap<Rc<Inputs>, u32>,
    limit: usize,
    pictures: HashMap<PictureKey, Picture>,
    /// Handles no picture has.
    free: Vec<ImageHandle>,
    frame: u64,
}

/// The paint images of a page and its frames.
#[derive(Default)]
pub(crate) struct PaintImages(RefCell<State>);

impl PaintImages {
    /// Whether the renderer holds pictures the document's painters drew.
    pub(crate) fn holds_pictures(&self) -> bool {
        self.0.borrow().pictures.values().any(|p| p.handle.is_some())
    }

    /// Gives the paint images of `used`, the used style of a box with `style`, their inputs.
    pub(crate) fn use_in(&self, pictures: &Pictures, style: &ComputedStyle, used: &mut BoxStyle) {
        if !css::shown_by(used) { return; }
        let state = &mut *self.0.borrow_mut();
        let mut exchange = |images: &mut Vec<BackgroundImage>| for image in images {
            if let Some(call) = css::call_of(image) { *image = css::image(state.index(pictures, style, &call)); }
        };
        if used.paint.background_images.iter().any(|i| css::call_of(i).is_some()) { exchange(&mut used.paint_mut().background_images); }
        if used.fx.mask.as_ref().is_some_and(|m| m.images.iter().any(|i| css::call_of(i).is_some())) {
            if let Some(mask) = &mut used.fx_mut().mask { exchange(&mut std::sync::Arc::make_mut(mask).images); }
        }
        if let (Some(call), Some(ext)) = (css::border_call(used), used.ext.as_mut()) {
            ext.set_extra(PropId::BorderImageSource, Some(css::image_css(state.index(pictures, style, &call))));
        }
    }
}

impl State {
    /// The index of the image `call` names in a box with `style`; `None` when it is invalid: no
    /// painter has the name, or the arguments are not those it takes (§4).
    fn index(&mut self, pictures: &Pictures, style: &ComputedStyle, call: &str) -> Option<u32> {
        let painters = self.painters.get(&self.doc?)?;
        let (name, arguments) = css::name_and_arguments(&substituted(style, call)?)?;
        let painter = painters.get(&name)?;
        let arguments = painter.take(style, &arguments, self.viewport)?;
        let properties = painter.definition.properties.iter().map(|name| {
            let text = css::unspell_computed(computed(style, name), style);
            let pictures = if text.contains("url(") { loaded_pictures(pictures, &text) } else { Vec::new() };
            (name.clone(), Value { text, listing: self.listings.get(name).copied(), pictures })
        }).collect();
        let inputs = Inputs { doc: self.doc?, painter: painter.id, name, properties, arguments };
        if let Some(&index) = self.by_inputs.get(&inputs) { return Some(index); }
        let inputs = Rc::new(inputs);
        let index = self.first + self.images.len() as u32;
        self.images.push(inputs.clone());
        self.by_inputs.insert(inputs, index);
        Some(index)
    }
}

impl Painter {
    /// The computed values of the `arguments` of a call, when they match what the painter takes.
    fn take(&self, style: &ComputedStyle, arguments: &[String], viewport: ViewportCtx) -> Option<Vec<Value>> {
        let syntaxes = &self.definition.arguments;
        if syntaxes.len() != arguments.len() { return None; }
        if arguments.is_empty() { return Some(Vec::new()); }
        let block: String = arguments.iter().enumerate().map(|(i, a)| format!("{}: {a};", argument_name(i))).collect();
        let (computed, _) = self.arguments.compute_keyframe_style(style, None, &makepad_web_css::parse_inline_style(&block), viewport);
        (0..arguments.len()).map(|i| {
            let name = argument_name(i);
            let text = serialize(computed.custom_properties.get(&name)?).trim().to_owned();
            let listing = self.arguments.registry().get(&name).map(|rule| crate::cssom_js::typed_om::listing(&rule.syntax));
            Some(Value { text, listing, pictures: Vec::new() })
        }).collect()
    }
}

/// The computed value of `name` a paint class reads; an unset custom property is empty (§5.2).
fn computed(style: &ComputedStyle, name: &str) -> String {
    use crate::cssom_js::typed_om::{computed_value, transform_list};
    if name.starts_with("--") {
        return style.custom_properties.get(name).map(|v| serialize(v).trim().to_owned()).unwrap_or_default();
    }
    let computed = if name == "transform" { transform_list(&style.box_style.fx.transform) } else { computed_value(style, name) };
    computed.unwrap_or_else(|| makepad_web_css::serialize_computed_property(style, None, None, Default::default(), name))
}

fn loaded_pictures(pictures: &Pictures, css: &str) -> Vec<(String, usize)> {
    crate::tree_build::build_images::image_list_sources(css).into_iter().flatten().filter_map(|source| {
        let &idx = pictures.background_urls.get(&source.url)?;
        matches!(pictures.states[idx], ImageState::Raster { .. }).then_some((source.url, idx))
    }).collect()
}

/// The text of a call with its `var()` references replaced, in an element with `style`.
pub(crate) fn substituted(style: &ComputedStyle, call: &str) -> Option<String> {
    static ENGINE: OnceLock<StyleEngine> = OnceLock::new();
    if !call.contains("var(") { return Some(call.to_owned()); }
    let block = makepad_web_css::parse_inline_style(&format!("--ua-paint: {call}"));
    let (computed, _) = ENGINE.get_or_init(StyleEngine::new).compute_keyframe_style(style, None, &block, ViewportCtx::default());
    css::normalized(&serialize(computed.custom_properties.get("--ua-paint")?))
}

/// The document whose boxes are built next is `h`'s.
pub(crate) fn enter(h: &WebHost) {
    if !css::in_use() { return; }
    let state = &mut *h.page.pictures.paint.0.borrow_mut();
    let doc = h.page.doc;
    // A document without a worklet may have the id of a former one that had painters.
    if !crate::paint_worklet_js::has_worklet(h, doc) { state.painters.remove(&doc); }
    (state.doc, state.viewport) = (Some(doc), h.media_ctx());
    state.listings = state.painters.get(&doc).into_iter().flat_map(HashMap::values).flat_map(|p| &p.definition.properties).filter_map(|name| {
        Some((name.clone(), crate::cssom_js::typed_om::listing(&h.engine.registry().get(name)?.syntax)))
    }).collect();
}

/// Adds the painters both global scopes of `doc`'s worklet registered.
pub(crate) fn define(h: &mut WebHost, doc: NodeId, definitions: Vec<Definition>) {
    if definitions.is_empty() { return; }
    for definition in definitions {
        let mut arguments = StyleEngine::new();
        for (i, syntax) in definition.arguments.iter().enumerate() {
            let Some(syntax) = parse_syntax(syntax) else { continue };
            let _ = arguments.register_property(PropertyRule { name: argument_name(i), syntax, inherits: false, initial: None });
        }
        let state = &mut *h.page.pictures.paint.0.borrow_mut();
        state.registered += 1;
        let painter = Painter { id: state.registered, definition, arguments };
        state.painters.entry(doc).or_default().insert(painter.definition.name.clone(), Rc::new(painter));
    }
    rebuild(h);
}

/// Builds the boxes of the documents with painters again: what a `paint()` names there, or what
/// its painter reads, is another than it was.
pub(crate) fn rebuild(h: &mut WebHost) {
    let docs: Vec<NodeId> = h.page.pictures.paint.0.borrow().painters.keys().copied().collect();
    for doc in docs { h.mark_layout_dirty_for(doc); }
}

/// A paint image in the frame's list: its item, its picture's key and its tile's device pixels.
struct Shown { slot: usize, key: Option<PictureKey> }

/// The pixels a tile covers (§5: the image is drawn at its concrete object size, on whole pixels).
fn device_size(tile: Rect, dpi: f32) -> [u32; 2] {
    let side = |at: f32, len: f32| ((at + len) * dpi).round() - (at * dpi).round();
    [side(tile.x, tile.width).max(0.0) as u32, side(tile.y, tile.height).max(0.0) as u32]
}

/// Puts a repeated tile on the pixels its picture was drawn for, along the axes on which no
/// second tile shows in full: there the picture fills the box, and more tiles would drift.
fn on_pixels(shown: Rect, tile: &mut Rect, pitch: &mut Size, dpi: f32) {
    let axis = |at: &mut f32, len: &mut f32, pitch: &mut f32, shown: f32| {
        if *pitch != *len || shown >= 2.0 * *len { return; }
        let [start, end] = [*at, *at + *len].map(|edge| (edge * dpi).round() / dpi);
        if end > start { (*at, *len, *pitch) = (start, end - start, end - start); }
    };
    axis(&mut tile.x, &mut tile.width, &mut pitch.width, shown.width);
    axis(&mut tile.y, &mut tile.height, &mut pitch.height, shown.height);
}

/// Draws the paint images of the frame's list that have no picture at their size yet, and shows
/// the pictures of all. Whether a picture is new.
///
/// Cost: a pass over the list and a lookup per paint image in it; a painter runs once per set of
/// inputs and size.
pub(crate) fn draw(h: &mut WebHost, events: &mut Events) -> bool {
    if !css::in_use() { return false; }
    let dpi = h.dpi;
    let (shown, missing) = {
        let Some(items) = h.paint_cache.frame_items_mut() else { return false };
        let state = &mut *h.page.pictures.paint.0.borrow_mut();
        state.frame += 1;
        let (mut shown, mut missing) = (Vec::new(), Vec::new());
        for (slot, item) in items.iter().enumerate() {
            let DisplayItem::FillGradient(g) = item else { continue };
            let Some(index) = css::image_index(&g.fill) else { continue };
            let [width, height] = device_size(g.tile, dpi);
            let inputs = index.checked_sub(state.first).and_then(|i| state.images.get(i as usize));
            let key = inputs.filter(|_| width > 0 && height > 0).map(|i| (i.clone(), [width, height, dpi.to_bits()]));
            if let Some(key) = &key {
                let picture = state.pictures.entry(key.clone()).or_insert_with(|| {
                    missing.push(key.clone());
                    Picture { handle: None, seen: 0 }
                });
                picture.seen = state.frame;
            }
            shown.push(Shown { slot, key });
        }
        (shown, missing)
    };
    if shown.is_empty() { return false; }
    let drawn = !missing.is_empty() && draw_missing(h, missing, events);
    let forgotten = {
        let Some(items) = h.paint_cache.frame_items_mut() else { return drawn };
        let state = &mut *h.page.pictures.paint.0.borrow_mut();
        for Shown { slot, key } in shown {
            let DisplayItem::FillGradient(g) = &mut items[slot] else { continue };
            match key.and_then(|key| state.pictures.get(&key)?.handle) {
                Some(handle) => {
                    let (rect, radii, mut tile, mut pitch) = (g.rect, g.radii, g.tile, g.pitch);
                    on_pixels(rect, &mut tile, &mut pitch, dpi);
                    items[slot] = DisplayItem::from(FillImageData { rect, radii, tile, pitch, picture: PictureRef::Image(handle) });
                }
                None => g.fill = css::nothing(),
            }
        }
        state.forget_images()
    };
    if forgotten { rebuild(h); }
    drawn
}

/// Calls the painters of `missing` and uploads what they drew. Pictures that went out of sight
/// longest ago give up their handles; as many as the frame shows are kept, for what scrolls back.
fn draw_missing(h: &mut WebHost, missing: Vec<PictureKey>, events: &mut Events) -> bool {
    let mut drawn = Vec::with_capacity(missing.len());
    for key in missing {
        let (inputs, [width, height, dpi]) = &key;
        let picture = crate::paint_worklet_js::paint(h, inputs, [*width, *height], f32::from_bits(*dpi));
        drawn.extend(picture.map(|picture| (key, picture)));
    }
    events.append(&mut h.events_out);
    let state = &mut *h.page.pictures.paint.0.borrow_mut();
    let given_up = state.give_up_unseen();
    let any = !drawn.is_empty();
    let mut put = |handle, (width, height, rgba)| events.push(RuntimeEvent::Resource(ResourceOp::PutImageRgba { handle, width, height, rgba }));
    let mut unused = given_up.into_iter();
    for (key, pixels) in drawn {
        let handle = unused.next().or_else(|| state.free.pop()).unwrap_or_else(|| ImageHandle(h.worker.handle()));
        put(handle, pixels);
        if let Some(picture) = state.pictures.get_mut(&key) { picture.handle = Some(handle); }
    }
    // The others keep no pixels while they wait.
    for handle in unused {
        events.push(RuntimeEvent::Resource(ResourceOp::RemoveImage { handle }));
        state.free.push(handle);
    }
    any
}

impl State {
    /// Drops the pictures the frame does not show, but for the latest, and returns their handles.
    fn give_up_unseen(&mut self) -> Vec<ImageHandle> {
        let frame = self.frame;
        let mut unseen: Vec<(u64, PictureKey)> = self.pictures.iter().filter(|(_, p)| p.seen != frame).map(|(k, p)| (p.seen, k.clone())).collect();
        let shown = self.pictures.len() - unseen.len();
        unseen.sort_unstable_by_key(|&(seen, _)| std::cmp::Reverse(seen));
        unseen.into_iter().skip(shown).filter_map(|(_, key)| self.pictures.remove(&key)?.handle).collect()
    }

    /// Forgets the images once there are many more than boxes that show one. The boxes are then
    /// to be built again, which names those that are left.
    fn forget_images(&mut self) -> bool {
        let count = self.images.len();
        if self.limit == 0 { self.limit = FIRST_LIMIT.max(2 * count); }
        if count <= self.limit { return false; }
        self.first = if self.first > 1 << 23 { 0 } else { self.first + count as u32 };
        self.images.clear();
        self.by_inputs.clear();
        self.limit = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tile_that_fills_the_box_is_on_whole_pixels() {
        let placed = |shown: Rect, mut tile: Rect, mut pitch: Size, dpi| { on_pixels(shown, &mut tile, &mut pitch, dpi); (tile, pitch) };
        let whole = Rect::new(8.0, 8.0, 100.5, 200.5);
        assert_eq!(device_size(whole, 1.0), [101, 201]);
        assert_eq!(placed(whole, whole, Size::new(100.5, 200.5), 1.0), (Rect::new(8.0, 8.0, 101.0, 201.0), Size::new(101.0, 201.0)));
        assert_eq!(placed(whole, whole, Size::new(100.5, 200.5), 2.0), (whole, Size::new(100.5, 200.5)), "they are whole at this density");
        assert_eq!(placed(whole, whole, Size::ZERO, 1.0), (whole, Size::ZERO), "not repeated");
        let small = Rect::new(8.0, 8.0, 10.5, 200.5);
        assert_eq!(placed(whole, small, Size::new(10.5, 200.5), 1.0), (Rect::new(8.0, 8.0, 10.5, 201.0), Size::new(10.5, 201.0)), "ten tiles in a row");
    }
}
