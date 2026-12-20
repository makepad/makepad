//! Image capture is ordered with draws. Motion is coalesced separately so a
//! pointer report does not have to wait behind a frame or schedule a repaint.
#![forbid(unsafe_code)]

use super::*;
use makepad_os_nv::disp_gb202::{CursorImage, CursorUpdate};

// A snapshot can cover the entire largest RGBA32F cursor in one submission.
const _: () = assert!(16 * (exec::CURSOR_IMAGE_MAX as usize).pow(2) <= STAGING_BYTES);

#[derive(Default)]
pub(super) struct Cursor {
    image: Option<CursorImage>,
    position: [i32; 2],
    hidden: bool,
    changed: bool,
    moved: bool,
}

pub(super) struct Capture {
    window: Id,
    texture: Id,
    hotspot: [f32; 2],
    submitted: Option<(usize, u64)>,
}

impl Sess {
    pub(super) fn cursor_command(&mut self, cmd: exec::OsCmd) -> bool {
        match cmd {
            exec::OsCmd::CursorImage { id, texture, hotspot } => {
                self.push(Op::Cursor(Capture { window: id, texture, hotspot, submitted: None }));
            }
            exec::OsCmd::CursorMove { id, pos, visible } => {
                let cursor = self.cursors.entry(id).or_default();
                cursor.position = pos.map(|v| v.round() as i32);
                cursor.hidden = !visible;
                cursor.moved = true;
            }
            _ => return false,
        }
        true
    }

    pub(super) fn pointer_motion(&mut self, id: Id, position: [i32; 2]) {
        let cursor = self.cursors.entry(id).or_default();
        cursor.position = position;
        cursor.moved = true;
    }

    pub(super) fn capture_cursor(&mut self, st: &mut GpuBridgeState, capture: &mut Capture) -> Result<bool, i32> {
        let image = if capture.texture.is_none() {
            None
        } else {
            let surface = self.tex.get(&capture.texture).and_then(Tex::surface).ok_or(-ENODEV)?;
            let staging = self.opened.ok_or(-ENODEV)?.staging;
            // Keep this command at the head until the CPU has copied the
            // completed range. The staging producer cannot wrap over it.
            if capture.submitted.is_none() {
                let size = (surface.w * surface.h * surface.format.bytes_per_texel()) as usize;
                let Some(at) = self.room(st, size) else { return Ok(false) };
                let Some(fence) = st.capture_cursor(self.owner, staging, at, &surface)? else { return Ok(false) };
                self.staging.commit(at, at + size, fence);
                self.last_fence = self.last_fence.max(fence);
                capture.submitted = Some((at, fence));
            }
            let (at, fence) = capture.submitted.unwrap();
            if self.completed < fence { return Ok(false); }
            Some(st.cursor_image(staging, at, &surface, capture.hotspot)?)
        };
        let cursor = self.cursors.entry(capture.window).or_default();
        cursor.image = image;
        cursor.changed = true;
        Ok(true)
    }

    pub(super) fn cursor_selected(&mut self, window: Id) {
        if let Some(cursor) = self.cursors.get_mut(&window) { cursor.changed = true; }
    }

    pub(super) fn cursor_closed(&mut self, st: &mut GpuBridgeState, window: Id) {
        if self.cursors.remove(&window).is_some() && st.cursor_window(self.owner) == Some(window) {
            st.clear_cursor();
        }
    }

    pub(super) fn submit_cursor(&mut self, st: &mut GpuBridgeState) -> bool {
        if self.cursors.is_empty() { return true; }
        let Some(window) = st.cursor_window(self.owner) else { return true };
        let Some(cursor) = self.cursors.get_mut(&window) else { return true };
        let update = if cursor.changed {
            cursor.image.as_ref().map_or(CursorUpdate::Clear, CursorUpdate::Image)
        } else if cursor.moved && cursor.image.is_some() {
            CursorUpdate::Move
        } else {
            return true;
        };
        match st.update_cursor(update, cursor.position, !cursor.hidden) {
            Ok(false) => return false,
            Err(error) => println!("[hal-nv] cursor update failed ({error})"),
            Ok(true) => {}
        }
        cursor.changed = false;
        cursor.moved = false;
        true
    }
}

#[cfg(feature = "selftest")]
pub(super) fn check_routing() -> Result<(), String> {
    let mut displays = Displays::default();
    crate::ensure(displays.cursor_flag() == 0, || "cursor advertised without a channel".into())?;
    displays.hw_cursor = true;
    crate::ensure(displays.cursor_flag() == info_flags::HW_CURSOR, || "missing cursor capability".into())?;
    displays.virtual_display = Some(VirtualDisplay { width: 800, height: 600, refresh_mhz: 60_000, panels: Default::default() });
    crate::ensure(displays.cursor_flag() == 0, || "physical cursor advertised on virtual output".into())?;
    let (id, texture) = (Id::new(1, 1), Id::new(2, 1));
    let mut sess = Sess::new((22, 1), owner_of(22), 4096);
    let hotspot = [4.0, 5.0];
    crate::ensure(sess.cursor_command(exec::OsCmd::CursorImage { id, texture, hotspot })
        && matches!(sess.queue.front(), Some((_, Op::Cursor(c))) if c.window == id && c.texture == texture && c.hotspot == hotspot),
        || "cursor image lost its window or picture".into())?;
    crate::ensure(sess.cursor_command(exec::OsCmd::CursorMove { id, pos: [7.0, 9.0], visible: false })
        && sess.cursors.get(&id).is_some_and(|c| c.position == [7, 9] && c.hidden && c.moved),
        || "cursor hide or warp lost".into())?;
    sess.pointer_motion(id, [31, 23]);
    crate::ensure(sess.queue.len() == 1 && sess.cursors.get(&id).is_some_and(|c| c.position == [31, 23] && c.hidden),
        || "pointer report queued a draw or changed visibility".into())
}
