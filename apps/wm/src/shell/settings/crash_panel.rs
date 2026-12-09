#![forbid(unsafe_code)]
//! Native Makepad Crash & Recovery Panel rendering a structured `CrashReport`,
//! vector QR code (via `makepad-qr` with 4-module quiet zone), scrollable
//! 32-frame backtrace, "Copy Full Crash Log" button, and recovery actions.

use makepad_os_core::crash_report::{CrashReport, MAX_QR_PAYLOAD_BYTES};
use makepad_qr::Qr;
use makepad_shell_kit::ui::{cut_top, inset, rect, HAlign, Ico, ShellDraw};
use makepad_shell_kit::{alpha, darker, rgb, CtrlState, ShellTokens};
use makepad_widgets::*;

use super::backend::SettingsCommand;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashPanelHit {
    CopyDump,
    RestartApp,
    Dismiss,
    RebootSafeSlot,
}

#[derive(Default)]
pub struct CrashPanelUiState {
    pub scroll_frames: usize,
    pub copied_feedback_until_ms: u64,
    cached_qr: Option<(String, Qr)>,
}

impl CrashPanelUiState {
    pub fn scroll(&mut self, dy: f64, total_frames: usize) {
        let max_scroll = total_frames.saturating_sub(6);
        if dy > 0.5 {
            self.scroll_frames = (self.scroll_frames + 1).min(max_scroll);
        } else if dy < -0.5 {
            self.scroll_frames = self.scroll_frames.saturating_sub(1);
        }
    }

    pub fn format_and_encode_qr(&mut self, report: &CrashReport) -> Option<&Qr> {
        let mut buf = [0u8; MAX_QR_PAYLOAD_BYTES];
        let len = report.format_qr_payload(&mut buf);
        let payload = core::str::from_utf8(&buf[..len]).ok()?;
        let need_rebuild = self
            .cached_qr
            .as_ref()
            .is_none_or(|(cached, _)| cached != payload);
        if need_rebuild {
            let qr = Qr::encode(payload.as_bytes()).ok()?;
            self.cached_qr = Some((payload.to_string(), qr));
        }
        self.cached_qr.as_ref().map(|(_, q)| q)
    }

    pub fn handle_click(
        &mut self,
        hit: CrashPanelHit,
        report: &CrashReport,
        now_ms: u64,
    ) -> Option<SettingsCommand> {
        match hit {
            CrashPanelHit::CopyDump => {
                let mut dump = String::new();
                let _ = report.write_full_dump(&mut dump);
                self.copied_feedback_until_ms = now_ms.saturating_add(3000);
                Some(SettingsCommand::CopyCrashDump(dump))
            }
            CrashPanelHit::RestartApp | CrashPanelHit::Dismiss => {
                Some(SettingsCommand::DismissCrashReport)
            }
            CrashPanelHit::RebootSafeSlot => {
                Some(SettingsCommand::RequestReboot { safe_slot: true })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        d: &mut ShellDraw,
        tok: &ShellTokens,
        body: Rect,
        report: &CrashReport,
        now_ms: u64,
        hot: Option<CrashPanelHit>,
        hits: &mut Vec<(CrashPanelHit, Rect)>,
    ) {
        let fg = tok.popups.text;
        let crimson = rgb(0xDC, 0x26, 0x26);
        let mut rest = body;

        // 1. Colored header banner.
        let (banner, next) = cut_top(rest, 54.0);
        rest = cut_top(next, 10.0).1;
        d.bordered(cx, banner, alpha(crimson, 0.22), crimson, crimson, 0.0, 1.5);
        let b_in = inset(banner, 8.0);
        let (b_top, b_bot) = cut_top(b_in, 20.0);
        let title = format!(
            "{} — {}",
            report.source.label(),
            CrashReport::fault_vector_name(report.fault_vector)
        );
        let sub = format!(
            "Slot {} · Epoch {} · Domain {} · PC {:#018x} · CR2 {:#018x}",
            report.slot_char(),
            report.boot_epoch,
            report.domain_id,
            report.pc,
            report.fault_addr
        );
        d.label_elided(cx, b_top, true, tok.font.title, fg, HAlign::Left, &title);
        d.label_elided(cx, b_bot, false, tok.font.caption, darker(fg, 1.2), HAlign::Left, &sub);

        // 2. Reserve bottom action bar.
        let action_h = 34.0;
        let main_h = (rest.size.y - action_h - 10.0).max(120.0);
        let (main_area, next) = cut_top(rest, main_h);
        let (_, action_bar) = cut_top(next, 10.0);

        // Split main area into left diagnostics + right QR card.
        let qr_w = 196.0_f64.min((main_area.size.x * 0.36).max(140.0));
        let left_r = rect(
            main_area.pos.x,
            main_area.pos.y,
            (main_area.size.x - qr_w - 12.0).max(120.0),
            main_area.size.y,
        );
        let right_r = rect(
            left_r.pos.x + left_r.size.x + 12.0,
            main_area.pos.y,
            qr_w,
            main_area.size.y,
        );

        // Left: Summary + Registers + Scrollable Backtrace.
        let mut lrest = left_r;
        if !report.summary_str().is_empty() {
            let (sh, next) = cut_top(lrest, 16.0);
            let (st, next) = cut_top(next, 22.0);
            lrest = cut_top(next, 6.0).1;
            d.section_header(cx, sh, tok, fg, "SUMMARY");
            d.label_elided(cx, st, false, tok.font.body_small, fg, HAlign::Left, report.summary_str());
        }

        let (rh, next) = cut_top(lrest, 16.0);
        let (r1, next) = cut_top(next, 18.0);
        let (r2, next) = cut_top(next, 18.0);
        lrest = cut_top(next, 8.0).1;
        d.section_header(cx, rh, tok, fg, "REGISTERS");
        let reg1 = format!("PC {:#018x}   SP {:#018x}", report.pc, report.sp);
        let reg2 = format!("CR2 {:#018x}  FP {:#018x}  ERR {:#x}", report.fault_addr, report.fp, report.error_code);
        d.label_elided(cx, r1, false, tok.font.caption, fg, HAlign::Left, &reg1);
        d.label_elided(cx, r2, false, tok.font.caption, darker(fg, 1.2), HAlign::Left, &reg2);

        let frames = report.frames_slice();
        let (bh, mut brest) = cut_top(lrest, 18.0);
        let bt_hdr = format!("BACKTRACE ({} FRAMES)", frames.len());
        d.section_header(cx, bh, tok, fg, &bt_hdr);

        let max_scroll = frames.len().saturating_sub(6);
        let start = self.scroll_frames.min(max_scroll);
        for (idx, frame) in frames.iter().enumerate().skip(start) {
            if brest.size.y < 18.0 {
                break;
            }
            let (frow, next) = cut_top(brest, 18.0);
            brest = next;
            let line = if frame.sym_str().is_empty() {
                format!("#{:02} {:#018x} (+{:#x})", idx, frame.pc, frame.module_offset)
            } else {
                format!("#{:02} (+{:#x}) {}", idx, frame.module_offset, frame.sym_str())
            };
            d.label_elided(cx, frow, false, tok.font.caption, fg, HAlign::Left, &line);
        }

        // Right: Crisp integer-pitch vector QR code with 4-module quiet zone.
        d.bordered(cx, right_r, alpha(fg, 0.03), alpha(fg, 0.16), alpha(fg, 0.16), 0.0, 1.0);
        let qr_inner = inset(right_r, 8.0);
        if let Some(qr) = self.format_and_encode_qr(report).cloned() {
            let cells = (qr.size + 8) as f64; // 4-module quiet zone on each side
            let max_side = qr_inner.size.x.min((qr_inner.size.y - 24.0).max(60.0));
            let pitch = (max_side / cells).floor().max(1.0);
            let side = pitch * cells;
            let ox = (qr_inner.pos.x + (qr_inner.size.x - side) * 0.5).floor();
            let oy = qr_inner.pos.y.floor();
            let white = vec4(1.0, 1.0, 1.0, 1.0);
            let black = vec4(0.0, 0.0, 0.0, 1.0);
            d.solid(cx, rect(ox, oy, side, side), white);

            // Merge horizontal runs of dark modules to minimize quad count.
            for y in 0..qr.size {
                let mut x = 0;
                while x < qr.size {
                    if !qr.get(x, y) {
                        x += 1;
                        continue;
                    }
                    let start_x = x;
                    while x < qr.size && qr.get(x, y) {
                        x += 1;
                    }
                    let run_w = (x - start_x) as f64 * pitch;
                    d.solid(
                        cx,
                        rect(
                            ox + (start_x + 4) as f64 * pitch,
                            oy + (y + 4) as f64 * pitch,
                            run_w,
                            pitch,
                        ),
                        black,
                    );
                }
            }
            let cap_r = rect(qr_inner.pos.x, oy + side + 4.0, qr_inner.size.x, 18.0);
            d.label(cx, cap_r, false, tok.font.caption, darker(fg, 1.35), HAlign::Center, "Scan Crash QR");
        }

        // 3. Action bar: Copy Full Crash Log, Restart App, Dismiss, Reboot Safe Slot.
        let copied = now_ms < self.copied_feedback_until_ms;
        let copy_lbl = if copied { "Copied!" } else { "Copy Full Crash Log" };
        let btns = [
            (CrashPanelHit::CopyDump, Some(Ico::File), copy_lbl, 154.0, true),
            (CrashPanelHit::RestartApp, Some(Ico::Refresh), "Restart App", 112.0, false),
            (CrashPanelHit::Dismiss, Some(Ico::Close), "Dismiss", 86.0, false),
            (CrashPanelHit::RebootSafeSlot, Some(Ico::Power), "Reboot Safe Slot", 142.0, false),
        ];
        let mut bx = action_bar.pos.x;
        for (hit, ico, lbl, w, primary) in btns {
            if bx + w > action_bar.pos.x + action_bar.size.x + 1.0 {
                break;
            }
            let r = rect(bx, action_bar.pos.y, w, 30.0);
            let st = if hot == Some(hit) {
                CtrlState::Hover
            } else if primary {
                CtrlState::Selected
            } else {
                CtrlState::Normal
            };
            d.button(cx, r, tok, st, ico, lbl, tok.font.caption, fg, true);
            hits.push((hit, r));
            bx += w + 8.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::abi::FAULT_VEC_PAGE_FAULT;
    use makepad_os_core::crash_report::{BacktraceFrame, CrashSource, MAX_CRASH_FRAMES};

    #[test]
    fn crash_report_qr_payload_always_under_200_bytes_and_encodes() {
        let mut rep = CrashReport::empty(CrashSource::KernelFault);
        rep.boot_slot = 1;
        rep.boot_epoch = 999_999_999;
        rep.domain_id = 77;
        rep.fault_vector = FAULT_VEC_PAGE_FAULT;
        rep.error_code = 0x15;
        rep.pc = 0xffff_ffff_80fe_dcba;
        rep.fault_addr = 0xdead_beef_0000_1234;
        rep.set_summary(&"P".repeat(160));

        let sym64 = "M".repeat(64);
        for i in 0..MAX_CRASH_FRAMES {
            assert!(rep.push_frame(BacktraceFrame::new(
                0xffff_ffff_8000_0000 + (i as u64) * 0x1111,
                0x00ff_ee00 + (i as u64) * 0x10,
                &sym64,
            )));
        }

        let mut buf = [0u8; MAX_QR_PAYLOAD_BYTES];
        let len = rep.format_qr_payload(&mut buf);
        assert!(len <= MAX_QR_PAYLOAD_BYTES, "payload len {len} > 200");
        assert!(CrashReport::verify_qr_payload_crc(&buf[..len]));

        let qr = Qr::encode(&buf[..len]).expect("makepad_qr::Qr::encode must succeed");
        assert!(qr.version >= 1 && qr.version <= 10);
        assert_eq!(qr.size, 17 + 4 * qr.version);
        assert!(qr.get(3, 3), "top-left finder center dark");

        // Also verify CrashPanelUiState caches and encodes cleanly.
        let mut ui = CrashPanelUiState::default();
        let encoded = ui.format_and_encode_qr(&rep).expect("UI QR encode");
        assert_eq!(encoded.size, qr.size);
    }
}
