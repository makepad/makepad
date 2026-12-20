#![forbid(unsafe_code)]

//! `cross-fade()` background layers: the weighted blend of gradient sources, folded into one
//! gradient when their stops line up, else drawn as nested opacity groups.

use makepad_web_css::{BackgroundImage, CrossFade, CrossFadeSource};
use makepad_web_types::{BorderRadii, Color, DisplayItem, FillGradientData, GradientFill, Rect, Size};

/// CSS Images 4 distributes the unassigned percentage equally, normalizes an
/// overfull sum and leaves an underfull sum transparent. Nested blends use
/// their own percentages before contributing to the outer image.
fn fade_gradients(fade: &CrossFade, weight: f64, tile: Size, fills: &mut Vec<(GradientFill, f64)>) -> Option<()> {
    let specified: f64 = fade.items.iter().filter_map(|item| item.pct.map(f64::from)).sum();
    let omitted = fade.items.iter().filter(|item| item.pct.is_none()).count();
    let share = (100.0 - specified).max(0.0) / omitted.max(1) as f64;
    for item in &fade.items {
        let w = weight * item.pct.map_or(share, f64::from) / specified.max(100.0);
        if w == 0.0 { continue; }
        match &item.source {
            CrossFadeSource::Nested(nested) => fade_gradients(nested, w, tile, fills)?,
            CrossFadeSource::Image(BackgroundImage::Gradient(g)) => {
                let mut fill = g.resolve(tile);
                if g.repeating && !fill.repeating {
                    let color = g.stops.last()?.color;
                    for stop in &mut fill.stops { stop.color = color; }
                }
                fills.push((fill, w));
            }
            CrossFadeSource::Image(BackgroundImage::None) => {}
            _ => return None,
        }
    }
    Some(())
}

pub(super) fn fade_layer(fade: &CrossFade, tile: Rect, pitch: Size, rect: Rect, radii: BorderRadii,
    out: &mut Vec<DisplayItem>) -> bool {
    let mut fills = Vec::new();
    if fade_gradients(fade, 1.0, Size::new(tile.width, tile.height), &mut fills).is_none() { return false; }
    if fills.is_empty() { return true; }
    let solid = |f: &GradientFill| f.stops.first().is_some_and(|s| f.stops.iter().all(|t| t.color == s.color));
    let template = fills.iter().find(|(f, _)| !solid(f)).unwrap_or(&fills[0]);
    let draw = |fill| DisplayItem::from(FillGradientData { rect, radii, tile, pitch, fill });
    let aligned = fills.iter().all(|(f, _)| solid(f) || (f.kind == template.0.kind && f.repeating == template.0.repeating
        && f.stops.len() == template.0.stops.len() && f.stops.iter().zip(&template.0.stops).all(|(a,b)| a.offset == b.offset)));
    let constant_alpha = fills.iter().all(|(f, _)| f.stops.first().is_some_and(|s| f.stops.iter().all(|t| t.color.a == s.color.a)));
    if aligned {
        // Premultiplied stop interpolation commutes with the weighted sum.
        let mut result = template.0.clone();
        let solids: Vec<_> = fills.iter().map(|(f, _)| solid(f)).collect();
        let mut lossy = false;
        for (i, stop) in result.stops.iter_mut().enumerate() {
            let mut premul = [0.0; 4];
            for ((f, w), solid) in fills.iter().zip(&solids) {
                let c = f.stops[if *solid { 0 } else { i }].color;
                let alpha = f64::from(c.a) * w;
                for (j, v) in [c.r, c.g, c.b].into_iter().enumerate() { premul[j] += f64::from(v) * alpha; }
                premul[3] += alpha;
            }
            if premul[3] <= 0.0 {
                stop.color = Color::TRANSPARENT;
                continue;
            }
            let ch = |n: usize| (premul[n] / premul[3]).round();
            // An 8-bit straight colour premultiplies back to a slightly different value.
            lossy |= (0..3).any(|j| (ch(j) * premul[3].round() / 255.0 - premul[j] / 255.0).abs() > 0.01);
            stop.color = Color::rgba(ch(0) as u8, ch(1) as u8, ch(2) as u8, premul[3].round() as u8);
        }
        if !(lossy && constant_alpha && fills.len() > 1) {
            out.push(draw(result));
            return true;
        }
    }
    // Constant-alpha images may have unrelated geometry. Within one isolated
    // group source-over with opacity w/(w + previous) gives a weighted mean,
    // without rounding the blend to an 8-bit straight colour.
    if !constant_alpha {
        return false;
    }
    let total: f64 = fills.iter().map(|(f, w)| f64::from(f.stops[0].color.a) * w / 255.0).sum();
    if total == 0.0 { return true; }
    out.push(DisplayItem::PushClip { rect, radii });
    out.push(DisplayItem::PushOpacity(total as f32));
    let mut sum = 0.0;
    for (mut fill, weight) in fills {
        let w = weight * f64::from(fill.stops[0].color.a) / 255.0;
        if w == 0.0 { continue; }
        for stop in &mut fill.stops { stop.color.a = 255; }
        sum += w;
        out.push(DisplayItem::PushOpacity((w / sum) as f32));
        out.push(DisplayItem::from(FillGradientData { rect, radii: BorderRadii::ZERO, tile, pitch, fill }));
        out.push(DisplayItem::PopOpacity);
    }
    out.push(DisplayItem::PopOpacity);
    out.push(DisplayItem::PopClip);
    true
}
