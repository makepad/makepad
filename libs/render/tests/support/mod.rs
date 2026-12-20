use makepad_draw::*;
use std::{cell::{Cell, RefCell}, rc::Rc};

/// The window's pixels once `done` holds and the frame that drew it finished: the backend, its
/// width and RGBA rows, top first. The wait is 30 s from the first frame drawn (a cold start's
/// shader builds come before it).
pub fn capture(cx: &Rc<RefCell<Cx>>, done: &Cell<bool>, frames: &Cell<(u32, u32)>) -> (u32, usize, Vec<u8>) {
    use makepad_draw::makepad_platform::makepad_hal::{self as hal_api, Hal, OpenReq, open_flags};
    let hal = Hal::global();
    let mut req = OpenReq::from_env(0, open_flags::OFFSCREEN_WINDOWS, 1.0);
    req.flags |= open_flags::OFFSCREEN_WINDOWS | open_flags::RETAIN_WINDOWS;
    let info = hal.open(&req);
    assert_ne!(info.backend, hal_api::backend_id::HEADLESS, "pixel comparisons require a GPU");
    cx.borrow_mut().hal_attach_session(info);
    let mut deadline = None;
    let pixels = loop {
        if frames.get().0 > 0 {
            let at = *deadline.get_or_insert_with(|| std::time::Instant::now() + std::time::Duration::from_secs(30));
            let (drawn, ready) = frames.get();
            assert!(std::time::Instant::now() < at, "the passes never painted whole: {drawn} frames drawn, the last {ready} with every pipeline in, {} pipelines pending", cx.borrow().pipelines_pending());
        }
        let mut cx = cx.borrow_mut();
        assert!(cx.hal_session_turn(1_000_000, true));
        let submitted = cx.frame_submission_serial();
        if done.get() && submitted != 0 && cx.frame_completion_serial() == submitted && cx.pipelines_pending() == 0 {
            if let Some(pixels) = hal.window_pixels(info.session, None) {
                break pixels;
            }
        }
    };
    hal.close(info.session);
    (info.backend, pixels.w as usize, pixels.rgba)
}
