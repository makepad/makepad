//! `QrCodeView`: a crisp vector QR code for a phone camera in Recovery.
//! The module pitch is a whole number of points and the origin is snapped,
//! so every module edge lands on the pixel grid; dark modules of a row are
//! merged into runs (one quad per run, not per module); and a white quiet
//! zone of `QUIET_ZONE` modules surrounds the symbol, as readers expect.
//!
//! Cost: the runs are rebuilt only when the payload changes; a draw is one
//! white quad plus one quad per run (a few hundred for a version 10 code).

use makepad_qr::Qr;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.QrCodeViewBase = #(QrCodeView::register_widget(vm))

    mod.widgets.QrCodeView = set_type_default() do mod.widgets.QrCodeViewBase{
        width: 196
        height: 196
        draw_module +: {color: #fff}
        draw_note +: {color: #f2bd8a text_style: theme.font_regular{font_size: 9}}
    }
}

/// Modules of white margin on every side.
pub const QUIET_ZONE: usize = 4;

/// One horizontal run of dark modules: row `y`, columns `x..x + len`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub y: usize,
    pub x: usize,
    pub len: usize,
}

/// Merges each row's dark modules into maximal horizontal runs.
pub fn dark_runs(qr: &Qr) -> Vec<Run> {
    let mut runs = vec![];
    for y in 0..qr.size {
        let mut x = 0;
        while x < qr.size {
            if !qr.get(x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < qr.size && qr.get(x, y) {
                x += 1;
            }
            runs.push(Run { y, x: start, len: x - start });
        }
    }
    runs
}

/// The symbol's placement in a `side` x `side` box: a whole-point module
/// pitch (at least 1) and the snapped top-left of the white square, which is
/// `(size + 2 * QUIET_ZONE) * pitch` wide.
pub fn qr_layout(qr_size: usize, origin: Vec2d, side: f64) -> (f64, Vec2d, f64) {
    let cells = (qr_size + 2 * QUIET_ZONE) as f64;
    let pitch = (side / cells).floor().max(1.0);
    let full = pitch * cells;
    let at = dvec2((origin.x + (side - full) * 0.5).floor(), (origin.y + (side - full) * 0.5).floor());
    (pitch, at, full)
}

#[derive(Script, ScriptHook, Widget)]
pub struct QrCodeView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[area]
    area: Area,
    #[live]
    draw_module: DrawColor,
    #[live]
    draw_note: DrawText,
    #[rust]
    payload: String,
    #[rust]
    qr: Option<(usize, Vec<Run>)>,
    #[rust]
    error: Option<String>,
}

impl QrCodeView {
    pub fn set_payload(&mut self, cx: &mut Cx, payload: &str) {
        if payload == self.payload {
            return;
        }
        self.payload = payload.into();
        match Qr::encode(payload.as_bytes()) {
            Ok(qr) => {
                self.qr = Some((qr.size, dark_runs(&qr)));
                self.error = None;
            }
            Err(e) => {
                self.qr = None;
                self.error = Some(e.to_string());
            }
        }
        self.area.redraw(cx);
    }
}

impl Widget for QrCodeView {
    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle_with_area(&mut self.area, walk);
        let Some((size, runs)) = &self.qr else {
            if let Some(e) = &self.error {
                self.draw_note.draw_abs(cx, rect.pos, e);
            }
            return DrawStep::done();
        };
        let side = rect.size.x.min(rect.size.y);
        let (pitch, at, full) = qr_layout(*size, rect.pos, side);
        self.draw_module.color = vec4(1.0, 1.0, 1.0, 1.0);
        self.draw_module.draw_abs(cx, Rect { pos: at, size: dvec2(full, full) });
        self.draw_module.color = vec4(0.0, 0.0, 0.0, 1.0);
        let q = QUIET_ZONE as f64;
        for run in runs {
            let pos = dvec2(at.x + (run.x as f64 + q) * pitch, at.y + (run.y as f64 + q) * pitch);
            self.draw_module.draw_abs(cx, Rect { pos, size: dvec2(run.len as f64 * pitch, pitch) });
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_apple_installer::{format_1tr_qr_payload, BootOutcome, DEFAULT_VOLUME};

    #[test]
    fn encodes_all_1tr_payloads_to_valid_qr_with_4_module_quiet_zone() {
        let longest = format!("MakepadOS-{}", "x".repeat(54));
        assert_eq!(longest.len(), 64);
        for name in [DEFAULT_VOLUME, longest.as_str()] {
            for outcome in [BootOutcome::Raw, BootOutcome::Macho] {
                let payload = format_1tr_qr_payload(name, outcome);
                assert!(payload.len() <= 213, "{outcome:?} payload for {name:?} is {} bytes", payload.len());
                let qr = Qr::encode(payload.as_bytes()).unwrap_or_else(|e| panic!("{outcome:?} {name:?}: {e}"));
                assert!(payload.contains("go.sh"), "the payload carries the short command");

                // The run merger covers exactly the dark modules, once each.
                let runs = dark_runs(&qr);
                let mut covered = vec![false; qr.size * qr.size];
                for r in &runs {
                    assert!(r.len > 0 && r.x + r.len <= qr.size, "run inside the symbol: {r:?}");
                    for x in r.x..r.x + r.len {
                        assert!(qr.get(x, r.y), "run covers a light module at ({x}, {})", r.y);
                        assert!(!std::mem::replace(&mut covered[r.y * qr.size + x], true), "module covered twice");
                    }
                }
                let dark = (0..qr.size * qr.size).filter(|i| qr.get(i % qr.size, i / qr.size)).count();
                let run_pixels: usize = runs.iter().map(|r| r.len).sum();
                assert_eq!(run_pixels, dark, "run_pixels == dark_count");

                // Whole-point pitch, snapped origin and a 4-module quiet zone.
                let (pitch, at, full) = qr_layout(qr.size, dvec2(10.3, 20.7), 196.0);
                assert_eq!(QUIET_ZONE, 4);
                assert!(pitch >= 1.0 && pitch.fract() == 0.0, "integer module pitch: {pitch}");
                assert_eq!((at.x.fract(), at.y.fract()), (0.0, 0.0), "snapped origin");
                assert_eq!(full, pitch * (qr.size + 8) as f64, "symbol plus 4 modules each side");
                assert!(full <= 196.0, "fits its box");
            }
        }
    }
}
