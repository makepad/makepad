//! Input shared by the two desktop protocols. Key indices come from makepad-key-code;
//! keysyms and the compose API follow os/linux/wayland/xkb_sys.rs.
use crate::{clipboard::ClipboardData, types::input};
use makepad_key_code::KeyCode;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::time::{Duration, Instant};

#[link(name = "xkbcommon")]
extern "C" {
    fn xkb_context_new(flags: u32) -> *mut c_void;
    fn xkb_context_unref(context: *mut c_void);
    fn xkb_keymap_new_from_string(
        context: *mut c_void,
        text: *const c_char,
        format: u32,
        flags: u32,
    ) -> *mut c_void;
    fn xkb_keymap_unref(keymap: *mut c_void);
    fn xkb_state_new(keymap: *mut c_void) -> *mut c_void;
    fn xkb_state_unref(state: *mut c_void);
    fn xkb_state_update_mask(
        state: *mut c_void,
        depressed: u32,
        latched: u32,
        locked: u32,
        dep_group: u32,
        lat_group: u32,
        group: u32,
    ) -> u32;
    fn xkb_state_key_get_one_sym(state: *mut c_void, key: u32) -> u32;
    fn xkb_state_mod_name_is_active(
        state: *mut c_void,
        name: *const c_char,
        component: u32,
    ) -> c_int;
    fn xkb_keymap_key_repeats(keymap: *mut c_void, key: u32) -> c_int;
    fn xkb_keysym_to_utf8(sym: u32, buffer: *mut c_char, size: usize) -> c_int;
    fn xkb_compose_table_new_from_locale(
        context: *mut c_void,
        locale: *const c_char,
        flags: u32,
    ) -> *mut c_void;
    fn xkb_compose_table_unref(table: *mut c_void);
    fn xkb_compose_state_new(table: *mut c_void, flags: u32) -> *mut c_void;
    fn xkb_compose_state_unref(state: *mut c_void);
    fn xkb_compose_state_feed(state: *mut c_void, sym: u32) -> u32;
    fn xkb_compose_state_get_status(state: *mut c_void) -> u32;
    fn xkb_compose_state_get_utf8(state: *mut c_void, buffer: *mut c_char, size: usize) -> c_int;
    fn xkb_compose_state_reset(state: *mut c_void);
}

pub(super) struct Keyboard {
    context: *mut c_void,
    keymap: *mut c_void,
    state: *mut c_void,
    compose: *mut c_void,
    // Held keys with the KeyCode they went down with.
    pub down: Vec<(u32, KeyCode)>,
    pub mods: u32,
    pub repeat: Option<(u32, Instant)>,
    pub rate: i32,
    pub delay: i32,
}
impl Keyboard {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let context = xkb_context_new(0);
            if context.is_null() {
                return Err("xkb_context_new failed".into());
            }
            let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
                .into_iter()
                .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
                .unwrap_or_else(|| "C".into());
            let locale = CString::new(locale).unwrap_or_else(|_| c"C".into());
            let table = xkb_compose_table_new_from_locale(context, locale.as_ptr(), 0);
            let compose = if table.is_null() {
                ptr::null_mut()
            } else {
                let state = xkb_compose_state_new(table, 0);
                xkb_compose_table_unref(table);
                state
            };
            Ok(Self {
                context,
                keymap: ptr::null_mut(),
                state: ptr::null_mut(),
                compose,
                down: Vec::new(),
                mods: 0,
                repeat: None,
                rate: 25,
                delay: 600,
            })
        }
    }
    pub fn keymap(&mut self, bytes: &[u8]) -> Result<(), String> {
        let text =
            CString::new(bytes.strip_suffix(&[0]).unwrap_or(bytes)).map_err(|e| e.to_string())?;
        unsafe {
            let map = xkb_keymap_new_from_string(self.context, text.as_ptr(), 1, 0);
            if map.is_null() {
                return Err("invalid compositor XKB keymap".into());
            }
            let state = xkb_state_new(map);
            if state.is_null() {
                xkb_keymap_unref(map);
                return Err("xkb_state_new failed".into());
            }
            if !self.state.is_null() {
                xkb_state_unref(self.state);
            }
            if !self.keymap.is_null() {
                xkb_keymap_unref(self.keymap);
            }
            self.state = state;
            self.keymap = map;
        }
        self.reset();
        Ok(())
    }
    pub fn mask(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        if self.state.is_null() {
            return;
        }
        unsafe {
            xkb_state_update_mask(self.state, depressed, latched, locked, 0, 0, group);
        }
        self.mods = [
            (c"Shift", input::MOD_SHIFT),
            (c"Control", input::MOD_CONTROL),
            (c"Mod1", input::MOD_ALT),
            (c"Mod4", input::MOD_LOGO),
        ]
        .into_iter()
        .fold(0, |bits, (name, bit)| {
            bits | if unsafe { xkb_state_mod_name_is_active(self.state, name.as_ptr(), 1 << 3) } > 0
            {
                bit
            } else {
                0
            }
        });
    }
    pub fn sym(&self, key: u32) -> u32 {
        if self.state.is_null() {
            0
        } else {
            unsafe { xkb_state_key_get_one_sym(self.state, key) }
        }
    }
    /// KeyCode for a key event: the code recorded at press while held, else from the current keysym.
    pub fn code(&self, key: u32) -> KeyCode {
        match self.down.iter().find(|&&(k, _)| k == key) {
            Some(&(_, code)) => code,
            None => keycode(self.sym(key)),
        }
    }
    pub fn pressed(&mut self, key: u32) {
        let code = keycode(self.sym(key));
        self.down.retain(|&(k, _)| k != key);
        self.down.push((key, code));
        if self.rate > 0
            && !self.keymap.is_null()
            && unsafe { xkb_keymap_key_repeats(self.keymap, key) } != 0
        {
            self.repeat = Some((
                key,
                Instant::now() + Duration::from_millis(self.delay.max(0) as u64),
            ));
        }
    }
    pub fn released(&mut self, key: u32) {
        self.down.retain(|&(k, _)| k != key);
        if self.repeat.is_some_and(|(k, _)| k == key) {
            self.repeat = None;
        }
    }
    pub fn tick(&mut self) -> Option<u32> {
        let (key, due) = self.repeat?;
        if self.rate <= 0 {
            self.repeat = None;
            return None;
        }
        if Instant::now() < due {
            return None;
        }
        // Missed beats coalesce, like pointer motion; never burst stale repeat input after resize.
        self.repeat = Some((
            key,
            Instant::now() + Duration::from_secs_f64(1.0 / self.rate as f64),
        ));
        Some(key)
    }
    pub fn reset(&mut self) {
        self.repeat = None;
        self.down.clear();
        if !self.compose.is_null() {
            unsafe {
                xkb_compose_state_reset(self.compose);
            }
        }
    }
    pub fn text(&mut self, sym: u32) -> String {
        unsafe {
            if !self.compose.is_null() {
                xkb_compose_state_feed(self.compose, sym);
                match xkb_compose_state_get_status(self.compose) {
                    1 => return String::new(), // composing
                    2 => {
                        let n = xkb_compose_state_get_utf8(self.compose, ptr::null_mut(), 0).max(0)
                            as usize;
                        let mut bytes = vec![0; n + 1];
                        xkb_compose_state_get_utf8(
                            self.compose,
                            bytes.as_mut_ptr().cast(),
                            bytes.len(),
                        );
                        xkb_compose_state_reset(self.compose);
                        bytes.truncate(n);
                        return String::from_utf8_lossy(&bytes).into_owned();
                    }
                    3 => {
                        xkb_compose_state_reset(self.compose);
                        return String::new();
                    }
                    _ => {}
                }
            }
            let mut bytes = [0u8; 8]; // one keysym's UTF-8 scalar plus its terminator
            let n = xkb_keysym_to_utf8(sym, bytes.as_mut_ptr().cast(), bytes.len());
            if n > 0 {
                String::from_utf8_lossy(&bytes[..n as usize - 1]).into_owned()
            } else {
                String::new()
            }
        }
    }
}
impl Drop for Keyboard {
    fn drop(&mut self) {
        unsafe {
            if !self.compose.is_null() {
                xkb_compose_state_unref(self.compose);
            }
            if !self.state.is_null() {
                xkb_state_unref(self.state);
            }
            if !self.keymap.is_null() {
                xkb_keymap_unref(self.keymap);
            }
            xkb_context_unref(self.context);
        }
    }
}

pub(super) fn cstring(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap()
}
pub(super) fn shortcut(modifiers: u32) -> bool {
    modifiers & (input::MOD_CONTROL | input::MOD_LOGO) != 0
}
pub(super) fn printable(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(char::is_control)
}

/// Whether a caption press follows the first by under 350 ms and under 5 points on each axis.
pub(super) fn closes_caption_double(elapsed_ms: u64, dx: f64, dy: f64) -> bool {
    elapsed_ms < 350 && dx.abs() < 5.0 && dy.abs() < 5.0
}

pub(super) fn button(code: u32) -> u32 {
    match code {
        0x110 | 1 => 1,
        0x111 | 3 => 2,
        0x112 | 2 => 4,
        // most mice send their back/forward thumb buttons as BTN_SIDE/BTN_EXTRA (X11 buttons 8/9),
        // but some send BTN_BACK (0x116)/BTN_FORWARD (0x115)
        0x113 | 0x116 | 8 => 8,
        0x114 | 0x115 | 9 => 16,
        _ => 0,
    }
}

/// The theme names cursor `cursor` goes by, best first: its CSS name, then the legacy X
/// names of themes without CSS names (`fleur` and the other core X cursors always load on
/// X11), then the arrow, so a cursor never goes missing.
pub(super) fn cursor_names(cursor: u32) -> impl Iterator<Item = &'static CStr> {
    use crate::types::cursor::*;
    let names: &[&CStr] = match cursor {
        CROSSHAIR => &[c"crosshair", c"cross"],
        HAND => &[c"pointer", c"hand2"],
        MOVE => &[c"move", c"fleur"],
        TEXT => &[c"text", c"xterm"],
        WAIT => &[c"wait", c"watch"],
        HELP => &[c"help", c"question_arrow"],
        NOT_ALLOWED => &[c"not-allowed", c"crossed_circle"],
        // `openhand` and `closedhand` are the Qt/KDE names
        GRAB => &[c"grab", c"openhand", c"hand1"],
        GRABBING => &[c"grabbing", c"closedhand", c"fleur"],
        N_RESIZE => &[c"n-resize", c"top_side"],
        NE_RESIZE => &[c"ne-resize", c"top_right_corner"],
        E_RESIZE => &[c"e-resize", c"right_side"],
        SE_RESIZE => &[c"se-resize", c"bottom_right_corner"],
        S_RESIZE => &[c"s-resize", c"bottom_side"],
        SW_RESIZE => &[c"sw-resize", c"bottom_left_corner"],
        W_RESIZE => &[c"w-resize", c"left_side"],
        NW_RESIZE => &[c"nw-resize", c"top_left_corner"],
        NS_RESIZE => &[c"ns-resize", c"sb_v_double_arrow"],
        NESW_RESIZE => &[c"nesw-resize", c"fd_double_arrow"],
        EW_RESIZE => &[c"ew-resize", c"sb_h_double_arrow"],
        NWSE_RESIZE => &[c"nwse-resize", c"bd_double_arrow"],
        COL_RESIZE => &[c"col-resize", c"sb_h_double_arrow"],
        ROW_RESIZE => &[c"row-resize", c"sb_v_double_arrow"],
        _ => &[c"default"],
    };
    names.iter().copied().chain([c"left_ptr"])
}

pub(super) const TEXT_MIMES: [&str; 4] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
];
pub(super) const URI_MIME: &str = "text/uri-list";
pub(super) const GNOME_FILES_MIME: &str = "x-special/gnome-copied-files";
pub(super) const PNG_MIME: &str = "image/png";
pub(super) const IMAGE_MIMES: [&str; 4] = [PNG_MIME, "image/jpeg", "image/webp", "image/bmp"];
pub(super) const HTML_MIME: &str = "text/html";
pub(super) const MARKDOWN_MIME: &str = "text/markdown";

pub(super) fn drag_mimes() -> impl Iterator<Item = &'static str> {
    [URI_MIME, GNOME_FILES_MIME]
        .into_iter()
        .chain(IMAGE_MIMES)
        .chain(TEXT_MIMES)
}

pub(super) fn preferred_drag_mime(mimes: &[String]) -> Option<&str> {
    drag_mimes().find(|mime| mimes.iter().any(|m| m == mime))
}

/// A rich read requests one representation of each kind. The paste chord inserts text.
pub(super) fn clipboard_mimes(
    rich: bool,
    mut offered: impl FnMut(&str) -> bool,
) -> Vec<&'static str> {
    let mut wanted = Vec::new();
    wanted.extend(TEXT_MIMES.into_iter().find(|m| offered(m)));
    wanted.extend(
        [URI_MIME, GNOME_FILES_MIME]
            .into_iter()
            .find(|m| offered(m)),
    );
    if rich {
        wanted.extend(
            [PNG_MIME, "image/bmp", "image/jpeg"]
                .into_iter()
                .find(|m| offered(m)),
        );
        wanted.extend(
            [HTML_MIME, MARKDOWN_MIME]
                .into_iter()
                .filter(|m| offered(m)),
        );
    }
    wanted
}

fn image_extension(mime: &str) -> Option<&'static str> {
    Some(match mime {
        PNG_MIME => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        _ => return None,
    })
}

pub(super) fn preview_drag_items(mime: &str) -> Vec<(u32, String)> {
    let extension = match mime {
        URI_MIME | GNOME_FILES_MIME => "file",
        m if TEXT_MIMES.contains(&m) => return vec![(input::drag_item::STRING, String::new())],
        m => match image_extension(m) {
            Some(ext) => ext,
            None => return Vec::new(),
        },
    };
    vec![(input::drag_item::FILE, format!("drop.{extension}"))]
}

pub(super) fn materialize_dropped_image(mime: &str, bytes: &[u8]) -> Option<(u32, String)> {
    use std::{
        fs,
        io::Write,
        os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        time::SystemTime,
    };
    extern "C" {
        fn getuid() -> u32;
    }
    let ext = image_extension(mime)?;
    if bytes.is_empty() {
        return None;
    }
    // On a shared /tmp another user may already own the default name. Only
    // return paths in a real directory whose entries that user cannot replace.
    let uid = unsafe { getuid() };
    let tmp = std::env::temp_dir();
    let dir = [
        tmp.join("makepad-drop"),
        tmp.join(format!("makepad-drop-{uid}")),
    ]
    .into_iter()
    .find(|dir| {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .is_ok()
            && fs::symlink_metadata(dir)
                .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0)
    })?;
    let time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let pid = std::process::id();
    // Exclusive creation also covers concurrent drops within one clock tick.
    for seq in 0u64.. {
        let path = dir.join(format!("drop-{pid}-{time}-{seq}.{ext}"));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        };
        if file.write_all(bytes).is_err() {
            let _ = fs::remove_file(path);
            return None;
        }
        return Some((input::drag_item::FILE, path.to_string_lossy().into_owned()));
    }
    None
}

fn bmp_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let u32_at = |at| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let u16_at = |at| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
    let offset = u32_at(10)? as usize;
    let header = u32_at(14)? as usize;
    let width = u32_at(18)? as i32;
    let height = u32_at(22)? as i32;
    if bytes.get(..2)? != b"BM"
        || header < 40
        || offset < header.checked_add(14)?
        || width <= 0
        || height == 0
        || u16_at(26)? != 1
        || u32_at(30)? != 0
    {
        return None;
    }
    let pixel_size = match u16_at(28)? {
        24 => 3,
        32 => 4, // BI_RGB stores BGRX; the reserved byte is not alpha.
        _ => return None,
    };
    let row_len = (width as usize).checked_mul(pixel_size)?;
    let stride = row_len.checked_add(3)? & !3;
    let rows = height.unsigned_abs() as usize;
    let pixels = bytes.get(offset..)?.get(..stride.checked_mul(rows)?)?;
    let mut rgba = Vec::with_capacity((width as usize).checked_mul(rows)?.checked_mul(4)?);
    for y in 0..rows {
        let start = (if height > 0 { rows - y - 1 } else { y }) * stride;
        for bgr in pixels[start..start + row_len].chunks_exact(pixel_size) {
            rgba.extend_from_slice(&[bgr[2], bgr[1], bgr[0], 255]);
        }
    }
    Some(crate::automation::png_rgba(
        width as u32,
        rows as u32,
        &rgba,
    ))
}

fn jpeg_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    use makepad_zune_jpeg::{
        makepad_zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
        JpegDecoder,
    };
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    let rgba = decoder.decode().ok()?;
    let (width, height) = decoder.dimensions()?;
    Some(crate::automation::png_rgba(
        width as u32,
        height as u32,
        &rgba,
    ))
}

fn uri_lines<'a>(mime: &str, text: &'a str) -> impl Iterator<Item = &'a str> {
    let mut lines = text.trim_end_matches('\0').lines().map(str::trim);
    let valid = mime != GNOME_FILES_MIME || matches!(lines.next(), Some("copy" | "cut"));
    lines.filter(move |s| valid && !s.is_empty() && !s.starts_with('#'))
}

pub(super) fn decode_clipboard(content: &mut ClipboardData, mime: &str, bytes: Vec<u8>) {
    if mime == PNG_MIME {
        content.png = bytes;
    } else if mime == "image/bmp" && content.png.is_empty() {
        content.png = bmp_to_png(&bytes).unwrap_or_default();
    } else if mime == "image/jpeg" && content.png.is_empty() {
        content.png = jpeg_to_png(&bytes).unwrap_or_default();
    } else if matches!(mime, URI_MIME | GNOME_FILES_MIME) {
        let mut seen: std::collections::HashSet<_> =
            content.files.iter().map(|(_, p)| p.clone()).collect();
        for uri in uri_lines(mime, &String::from_utf8_lossy(&bytes)) {
            if let Some(path) = file_url_path(uri) {
                if seen.insert(path.clone()) {
                    content.files.push((uri.to_string(), path));
                }
            }
        }
    } else if TEXT_MIMES.contains(&mime) || mime == HTML_MIME || mime == MARKDOWN_MIME {
        let text = match mime {
            HTML_MIME => &mut content.html,
            MARKDOWN_MIME => &mut content.markdown,
            _ => &mut content.text,
        };
        *text = String::from_utf8_lossy(&bytes)
            .trim_end_matches('\0')
            .to_string();
    }
}

fn file_url_path(uri: &str) -> Option<String> {
    let path = uri
        .strip_prefix("file://localhost/")
        .map(|p| format!("/{p}"))
        .or_else(|| uri.strip_prefix("file:///").map(|p| format!("/{p}")))?;
    let bytes = path.as_bytes();
    let mut decoded = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(a), Some(b)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                decoded.push((a * 16 + b) as u8);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    Some(String::from_utf8_lossy(&decoded).into_owned())
}

pub(super) fn decode_items(mime: &str, bytes: &[u8]) -> Vec<(u32, String)> {
    if matches!(mime, URI_MIME | GNOME_FILES_MIME) {
        uri_lines(mime, &String::from_utf8_lossy(bytes))
            .filter_map(|uri| match file_url_path(uri) {
                Some(path) => Some((input::drag_item::FILE, path)),
                None if mime == URI_MIME => Some((input::drag_item::STRING, uri.to_string())),
                None => None,
            })
            .collect()
    } else if IMAGE_MIMES.contains(&mime) {
        materialize_dropped_image(mime, bytes).into_iter().collect()
    } else {
        vec![(
            input::drag_item::STRING,
            String::from_utf8_lossy(bytes)
                .trim_end_matches('\0')
                .to_string(),
        )]
    }
}

/// Keep raw images in memory until the app accepts the drop. Leaving a target or
/// refusing its final position must not leave a file from a speculative read.
#[derive(Default)]
pub(super) struct DragData {
    pub items: Vec<(u32, String)>,
    image: Option<(String, Vec<u8>)>,
}

impl DragData {
    pub fn read(&mut self, mime: &str, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if IMAGE_MIMES.contains(&mime) {
            self.image = Some((mime.to_owned(), bytes));
        } else {
            self.items.extend(decode_items(mime, &bytes));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.image.is_none()
    }

    pub fn finish(self, accepted: bool) -> Vec<(u32, String)> {
        if let Some((mime, bytes)) = self.image {
            if accepted {
                return decode_items(&mime, &bytes);
            }
        }
        self.items
    }
}

pub(super) fn encode_uris(items: &[(u32, String)]) -> Vec<u8> {
    let mut out = String::new();
    for (_, path) in items
        .iter()
        .filter(|(kind, _)| *kind == input::drag_item::FILE)
    {
        out.push_str("file://");
        for b in path.bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                out.push(b as char);
            } else {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
        out.push_str("\r\n");
    }
    out.into_bytes()
}
pub(super) fn packed(items: &[(u32, String)]) -> Vec<u8> {
    crate::buffers::pack_drag_items(
        &items
            .iter()
            .map(|(k, s)| (*k, s.as_str()))
            .collect::<Vec<_>>(),
    )
}

// Key table ported from xkb_sys.rs:473-586, shared by X11 and Wayland.
pub(super) fn keycode(keysym: u32) -> KeyCode {
    match keysym {
        0x0061 | 0x0041 => KeyCode::KeyA,
        0x0062 | 0x0042 => KeyCode::KeyB,
        0x0063 | 0x0043 => KeyCode::KeyC,
        0x0064 | 0x0044 => KeyCode::KeyD,
        0x0065 | 0x0045 => KeyCode::KeyE,
        0x0066 | 0x0046 => KeyCode::KeyF,
        0x0067 | 0x0047 => KeyCode::KeyG,
        0x0068 | 0x0048 => KeyCode::KeyH,
        0x0069 | 0x0049 => KeyCode::KeyI,
        0x006a | 0x004a => KeyCode::KeyJ,
        0x006b | 0x004b => KeyCode::KeyK,
        0x006c | 0x004c => KeyCode::KeyL,
        0x006d | 0x004d => KeyCode::KeyM,
        0x006e | 0x004e => KeyCode::KeyN,
        0x006f | 0x004f => KeyCode::KeyO,
        0x0070 | 0x0050 => KeyCode::KeyP,
        0x0071 | 0x0051 => KeyCode::KeyQ,
        0x0072 | 0x0052 => KeyCode::KeyR,
        0x0073 | 0x0053 => KeyCode::KeyS,
        0x0074 | 0x0054 => KeyCode::KeyT,
        0x0075 | 0x0055 => KeyCode::KeyU,
        0x0076 | 0x0056 => KeyCode::KeyV,
        0x0077 | 0x0057 => KeyCode::KeyW,
        0x0078 | 0x0058 => KeyCode::KeyX,
        0x0079 | 0x0059 => KeyCode::KeyY,
        0x007a | 0x005a => KeyCode::KeyZ,

        0x0030 => KeyCode::Key0,
        0x0031 => KeyCode::Key1,
        0x0032 => KeyCode::Key2,
        0x0033 => KeyCode::Key3,
        0x0034 => KeyCode::Key4,
        0x0035 => KeyCode::Key5,
        0x0036 => KeyCode::Key6,
        0x0037 => KeyCode::Key7,
        0x0038 => KeyCode::Key8,
        0x0039 => KeyCode::Key9,

        0xffe9 | 0xffea => KeyCode::Alt,
        0xffe7 | 0xffe8 | 0xffeb | 0xffec => KeyCode::Logo,
        0xffe1 | 0xffe2 => KeyCode::Shift,
        0xffe3 | 0xffe4 => KeyCode::Control,

        0x003d => KeyCode::Equals,
        0x002d => KeyCode::Minus,
        0x005d => KeyCode::RBracket,
        0x005b => KeyCode::LBracket,
        0xff0d => KeyCode::ReturnKey,
        0x0060 => KeyCode::Backtick,
        0x003b => KeyCode::Semicolon,
        0x005c => KeyCode::Backslash,
        0x002c => KeyCode::Comma,
        0x002f => KeyCode::Slash,
        0x002e => KeyCode::Period,
        0xff09 | 0xfe20 => KeyCode::Tab,
        0x0020 => KeyCode::Space,
        0xff08 => KeyCode::Backspace,
        0xff1b => KeyCode::Escape,
        0xffe5 => KeyCode::Capslock,
        0xffae => KeyCode::NumpadDecimal,
        0xffaa => KeyCode::NumpadMultiply,
        0xffab => KeyCode::NumpadAdd,
        0xff7f => KeyCode::Numlock,
        0xffaf => KeyCode::NumpadDivide,
        0xff8d => KeyCode::NumpadEnter,
        0xffad => KeyCode::NumpadSubtract,
        0xffbd => KeyCode::NumpadEquals,
        0xffb0 => KeyCode::Numpad0,
        0xffb1 => KeyCode::Numpad1,
        0xffb2 => KeyCode::Numpad2,
        0xffb3 => KeyCode::Numpad3,
        0xffb4 => KeyCode::Numpad4,
        0xffb5 => KeyCode::Numpad5,
        0xffb6 => KeyCode::Numpad6,
        0xffb7 => KeyCode::Numpad7,
        0xffb8 => KeyCode::Numpad8,
        0xffb9 => KeyCode::Numpad9,

        0xffbe => KeyCode::F1,
        0xffbf => KeyCode::F2,
        0xffc0 => KeyCode::F3,
        0xffc1 => KeyCode::F4,
        0xffc2 => KeyCode::F5,
        0xffc3 => KeyCode::F6,
        0xffc4 => KeyCode::F7,
        0xffc5 => KeyCode::F8,
        0xffc6 => KeyCode::F9,
        0xffc7 => KeyCode::F10,
        0xffc8 => KeyCode::F11,
        0xffc9 => KeyCode::F12,

        0xff61 => KeyCode::PrintScreen,
        0xff14 => KeyCode::ScrollLock,
        0xff13 => KeyCode::Pause,
        0xff50 | 0xff95 => KeyCode::Home,
        0xff55 | 0xff9a => KeyCode::PageUp,
        0xffff | 0xff9f => KeyCode::Delete,
        0xff57 | 0xff9c => KeyCode::End,
        0xff56 | 0xff9b => KeyCode::PageDown,
        0xff51 | 0xff96 => KeyCode::ArrowLeft,
        0xff53 | 0xff98 => KeyCode::ArrowRight,
        0xff54 | 0xff99 => KeyCode::ArrowDown,
        0xff52 | 0xff97 => KeyCode::ArrowUp,
        0xff63 | 0xff9e => KeyCode::Insert,
        0x0027 => KeyCode::Quote,

        _ => KeyCode::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_copied_files_decodes_clipboard_and_drag_items() {
        let paths = ["/home/user/a b.png", "/tmp/c.jpg"];
        let uris = "file:///home/user/a%20b.png\n\nfile:///tmp/c.jpg\n";
        for action in ["copy", "cut"] {
            let bytes = format!("{action}\r\n{uris}").into_bytes();
            let items = decode_items(GNOME_FILES_MIME, &bytes);
            assert_eq!(items, paths.map(|p| (input::drag_item::FILE, p.into())));
            let mut data = ClipboardData::default();
            decode_clipboard(
                &mut data,
                URI_MIME,
                b"file://localhost/home/user/a%20b.png".to_vec(),
            );
            decode_clipboard(&mut data, GNOME_FILES_MIME, bytes);
            decode_clipboard(&mut data, URI_MIME, uris.as_bytes().to_vec());
            assert_eq!(
                data.files
                    .iter()
                    .map(|(_, p)| p.as_str())
                    .collect::<Vec<_>>(),
                paths
            );
        }
        assert!(decode_items(GNOME_FILES_MIME, uris.as_bytes()).is_empty());
        assert!(decode_items(GNOME_FILES_MIME, b"copy\nhttps://example.org/image").is_empty());
    }

    /// Every cursor asks for its CSS name first and ends on the arrow; the ones themes
    /// often lack CSS names for also go by their legacy X names.
    #[test]
    fn cursor_names_run_from_the_css_name_to_the_arrow() {
        use crate::types::cursor::*;
        let names = |cursor| cursor_names(cursor).map(|n| n.to_str().unwrap()).collect::<Vec<_>>();
        for cursor in DEFAULT..=ROW_RESIZE {
            let list = names(cursor);
            assert_eq!(list.last(), Some(&"left_ptr"), "{cursor}: {list:?}");
            assert!(list.len() >= 2 && list[0] != "left_ptr", "{cursor}: {list:?}");
        }
        assert_eq!(names(HAND), ["pointer", "hand2", "left_ptr"]);
        assert_eq!(names(TEXT), ["text", "xterm", "left_ptr"]);
        assert_eq!(names(NWSE_RESIZE), ["nwse-resize", "bd_double_arrow", "left_ptr"]);
        assert_eq!(names(HIDDEN), ["default", "left_ptr"]);
    }

    #[test]
    fn preferred_drag_mime_orders_uri_gnome_image_text() {
        let ordered = [
            URI_MIME,
            GNOME_FILES_MIME,
            PNG_MIME,
            "image/jpeg",
            "image/webp",
            "image/bmp",
            TEXT_MIMES[0],
        ];
        let mut offered = vec!["application/unknown".to_owned()];
        assert_eq!(preferred_drag_mime(&offered), None);
        for mime in ordered.into_iter().rev() {
            offered.push(mime.into());
            assert_eq!(preferred_drag_mime(&offered), Some(mime));
        }
        for (mime, name) in ordered.into_iter().zip([
            "drop.file",
            "drop.file",
            "drop.png",
            "drop.jpg",
            "drop.webp",
            "drop.bmp",
        ]) {
            assert_eq!(
                preview_drag_items(mime),
                [(input::drag_item::FILE, name.into())]
            );
        }
        assert_eq!(
            preview_drag_items(TEXT_MIMES[0]),
            [(input::drag_item::STRING, String::new())]
        );
        assert_eq!(
            clipboard_mimes(true, |m| ordered.contains(&m)),
            [TEXT_MIMES[0], URI_MIME, PNG_MIME]
        );
        assert_eq!(
            clipboard_mimes(true, |m| [GNOME_FILES_MIME, "image/webp", "image/jpeg"]
                .contains(&m)),
            [GNOME_FILES_MIME, "image/jpeg"]
        );
        assert_eq!(
            clipboard_mimes(false, |m| ordered.contains(&m)),
            [TEXT_MIMES[0], URI_MIME]
        );
    }

    // One grey pixel, with a single quantization table and one zero code for DC and AC.
    fn gray_jpeg() -> Vec<u8> {
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        jpeg.extend([1; 64]);
        jpeg.extend([0xff, 0xc0, 0, 11, 8, 0, 1, 0, 1, 1, 1, 0x11, 0]);
        jpeg.extend([0xff, 0xc4, 0, 38]);
        for table in [0, 0x10] {
            jpeg.extend([table, 1]);
            jpeg.extend([0; 16]);
        }
        jpeg.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 0x3f, 0xff, 0xd9]);
        jpeg
    }

    #[test]
    fn materialize_dropped_image_writes_temp_file() {
        let png = crate::automation::png_rgba(1, 1, &[1, 2, 3, 255]);
        for (mime, ext, bytes) in [(PNG_MIME, "png", png), ("image/jpeg", "jpg", gray_jpeg())] {
            let (kind, path) = materialize_dropped_image(mime, &bytes).unwrap();
            let stored = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert_eq!(kind, input::drag_item::FILE);
            assert_eq!(std::path::Path::new(&path).extension().unwrap(), ext);
            assert_eq!(stored, bytes);
        }
        assert!(materialize_dropped_image(PNG_MIME, &[]).is_none());
        assert!(materialize_dropped_image("text/plain", b"text").is_none());
        for accepted in [false, true] {
            let mut drop = DragData::default();
            drop.read("image/webp", b"raw WebP payload".to_vec());
            assert!(!drop.is_empty());
            assert!(drop.items.is_empty(), "a hover must not create a file");
            let items = drop.finish(accepted);
            if accepted {
                let [(kind, path)] = items.as_slice() else {
                    panic!("expected one image file")
                };
                let stored = std::fs::read(path).unwrap();
                std::fs::remove_file(path).unwrap();
                assert_eq!(*kind, input::drag_item::FILE);
                assert!(path.ends_with(".webp"));
                assert_eq!(stored, b"raw WebP payload");
            } else {
                assert!(items.is_empty());
            }
        }
    }

    #[test]
    fn bmp_clipboard_decodes_to_valid_png() {
        let mut bmp = vec![0; 54];
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&70u32.to_le_bytes());
        bmp[10] = 54;
        bmp[14] = 40;
        bmp[18] = 2;
        bmp[22] = 2;
        bmp[26] = 1;
        bmp[28] = 24;
        // Bottom-up BGR with two bytes of row padding.
        bmp.extend([255, 0, 0, 0, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0]);
        let expected = crate::automation::png_rgba(
            2,
            2,
            &[
                255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 255, 0, 255, 0, 255,
            ],
        );
        let mut data = ClipboardData::default();
        decode_clipboard(&mut data, "image/bmp", bmp.clone());
        assert_eq!(&data.png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&data.png[12..24], b"IHDR\0\0\0\x02\0\0\0\x02");
        assert_eq!(data.png, expected);
        assert!(bmp_to_png(&bmp[..69]).is_none());
        bmp[22..26].copy_from_slice(&(-2i32).to_le_bytes());
        bmp[28] = 32;
        bmp[54..].copy_from_slice(&[0, 0, 255, 0, 255, 255, 255, 0, 255, 0, 0, 0, 0, 255, 0, 0]);
        assert_eq!(bmp_to_png(&bmp), Some(expected));

        let mut data = ClipboardData::default();
        decode_clipboard(&mut data, "image/jpeg", gray_jpeg());
        assert_eq!(
            data.png,
            crate::automation::png_rgba(1, 1, &[128, 128, 128, 255])
        );
        let original = crate::automation::png_rgba(1, 1, &[1, 2, 3, 4]);
        decode_clipboard(&mut data, PNG_MIME, original.clone());
        decode_clipboard(&mut data, "image/bmp", bmp);
        assert_eq!(data.png, original);
    }

    #[test]
    fn caption_double_is_under_350_ms_and_5_points() {
        assert!(closes_caption_double(349, 4.9, -4.9), "just inside all three bounds");
        assert!(closes_caption_double(0, 0.0, 0.0), "zero elapsed time and distance are valid");
        assert!(!closes_caption_double(350, 0.0, 0.0), "350 ms is outside the time bound");
        assert!(!closes_caption_double(0, 5.0, 0.0), "5 points is outside the horizontal bound");
        assert!(!closes_caption_double(0, 0.0, -5.0), "-5 points is outside the vertical bound");
    }

    const TWO_KEY_KEYMAP: &str = concat!(
        "xkb_keymap {\n",
        "xkb_keycodes \"k\" { minimum = 8; maximum = 255; <MINS> = 20; <LFSH> = 50; };\n",
        "xkb_types \"t\" {\n",
        "  virtual_modifiers NumLock;\n",
        "  type \"ONE_LEVEL\" { modifiers = none; map[none] = Level1; };\n",
        "  type \"TWO_LEVEL\" { modifiers = Shift; map[Shift] = Level2; };\n",
        "};\n",
        "xkb_compat \"c\" { interpret Any + AnyOf(all) { action = SetMods(modifiers = modMapMods, clearLocks); }; };\n",
        "xkb_symbols \"s\" {\n",
        "  key <MINS> { type = \"TWO_LEVEL\", [ minus, underscore ] };\n",
        "  key <LFSH> { type = \"ONE_LEVEL\", [ Shift_L ] };\n",
        "  modifier_map Shift { <LFSH> };\n",
        "};\n",
        "};\n",
    );

    #[test]
    fn key_up_uses_the_code_from_key_down() {
        const MINUS: u32 = 20;
        const SHIFT_KEY: u32 = 50;
        const SHIFT_BIT: u32 = 1;
        let mut keyboard = Keyboard::new().unwrap();
        keyboard.keymap(TWO_KEY_KEYMAP.as_bytes()).unwrap();
        keyboard.mask(SHIFT_BIT, 0, 0, 0);
        keyboard.pressed(SHIFT_KEY);
        keyboard.pressed(MINUS);
        assert_eq!(keyboard.code(MINUS), KeyCode::Unknown);
        keyboard.mask(0, 0, 0, 0);
        keyboard.released(SHIFT_KEY);
        assert_eq!(keyboard.sym(MINUS), 0x002d);
        assert_eq!(keyboard.code(MINUS), KeyCode::Unknown);
        keyboard.released(MINUS);
        assert_eq!(keyboard.code(MINUS), KeyCode::Minus);
        keyboard.mask(SHIFT_BIT, 0, 0, 0);
        keyboard.pressed(MINUS);
        keyboard.reset();
        keyboard.mask(0, 0, 0, 0);
        assert_eq!(keyboard.code(MINUS), KeyCode::Minus);
    }
}
