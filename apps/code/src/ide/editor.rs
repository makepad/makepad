//! One editor tab: a file, editable, in the code view.
//!
//! CONTRACT (the shell calls these):
//! - `open(cx, root, rel)` loads the file (highlighted by its extension);
//!   the text is read and tokenized on a worker, the tab shows it when ready;
//! - `goto(cx, line, col)` puts the caret there and centres it (1-based),
//!   also right after `open`, before the text has arrived;
//! - `save(cx)` writes it (temp file + rename in the same folder, line ends
//!   and BOM as on disk); Cmd/Ctrl+S does the same while it has focus;
//! - `path()`;
//! - `check_disk(cx)` reloads a clean file that changed on disk, and shows
//!   a bar (Reload / Keep mine) over a dirty one; it also runs on its own
//!   when the code gets the keyboard and every 1.5 s while the window is
//!   active (a stat; the file is read only when its stamp moved);
//! - `agent_edited(cx, lines)` reloads after an agent edit and lights the
//!   changed 1-based line ranges, fading out over 1.5 s;
//! - it emits `FileEditorAction`s the shell uses for the tab title and the
//!   status bar.
//!
//! Keys in the code: Cmd/Ctrl+S save, Cmd/Ctrl+F find, Cmd/Ctrl+G (and
//! Ctrl+G) go to line, Cmd/Ctrl+Z undo, Shift+Cmd/Ctrl+Z or Ctrl+Y redo.
//!
//! A Markdown file has two views of its one document: SOURCE (the code view)
//! and FINAL (the text as it reads, `MarkdownEditor`). Cmd/Ctrl+/ or the keys
//! over the text switch between them, keeping the caret and its place on
//! screen.

use makepad_code_editor::code_view::{CodeView, CodeViewAction};
use makepad_code_editor::document::PreparedDocument;
use makepad_code_editor::history::NewGroup;
use makepad_code_editor::selection::Affinity;
use makepad_code_editor::session::{PreparedView, SelectionMode};
use makepad_code_editor::decoration::{Decoration, DecorationType};
use makepad_code_editor::inlays::InlineInlay;
use makepad_code_editor::text::Position;
use makepad_code_editor::{CodeDocument, CodeSession};
use makepad_code_agent::runs::{Diagnostic, Level, RunManager};
use makepad_markdown_editor::{BlockStyle, Mark, MarkdownEditor, MarkdownEditorAction, PrintUpdate, TableEdit};
use makepad_widgets::makepad_platform::thread::{Class, SignalToUI, TaskHandle};
use super::{IdeAction, Workspace};
use makepad_widgets::*;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Instant, SystemTime};

/// Larger files open with a notice instead of the text.
const MAX_FILE: u64 = 16 * 1024 * 1024;
/// How often the file's stamp is looked at while the window is active.
const POLL_SECONDS: f64 = 1.5;
/// An agent edit's wash: full strength this long, then fading out.
const WASH_HOLD: f64 = 0.3;
const WASH_SECONDS: f64 = 1.5;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.sdf.Finish

    mod.widgets.FileEditorBase = #(FileEditor::register_widget(vm))

    let BarText = Label{
        width: Fit
        height: Fit
        padding: 0
        text: ""
        draw_text +: {
            color: mod.look.text
            text_style: mod.look.mono{font_size: 8.5}
        }
    }

    /// A key in a bar: a chamfered hairline frame, the label in mono.
    let BarKey = ButtonFlat{
        height: 18
        padding: Inset{left: 8 right: 8 top: 0 bottom: 0}
        margin: 0
        draw_text +: {
            color: mod.look.text
            color_hover: mod.look.text_hi
            color_down: uniform(mod.look.text_hi)
            color_focus: uniform(mod.look.text_hi)
            text_style: mod.look.mono{font_size: 8.0}
        }
        draw_bg +: {
            ink: uniform(mod.look.meta)
            pixel: fn() {
                let p = self.pos * self.rect_size
                let px = 1.0 / max(self.draw_pass.dpi_factor, 0.5)
                let c = self.rect_size * 0.5
                let d = Finish.sd_chamfer(p, c, c - vec2(0.5, 0.5), 3.0)
                let edge = Finish.band(d, 0.0, px, px)
                let fill = Finish.cover(d, px)
                let wash = 0.05 + 0.12 * self.hover + 0.22 * self.down
                let a = clamp(fill * wash + edge * (0.55 + 0.45 * max(self.hover, self.focus)), 0.0, 1.0)
                return vec4(self.ink.rgb * a, a)
            }
        }
    }

    /// A small key in the find bar: just the glyph, lit on hover.
    let BarGlyph = ButtonFlat{
        width: 20
        height: 18
        padding: 0
        margin: 0
        align: Align{x: 0.5 y: 0.5}
        draw_text +: {
            color: mod.look.meta
            color_hover: mod.look.text_hi
            color_down: uniform(mod.look.agent)
            color_focus: uniform(mod.look.text_hi)
            text_style: mod.look.mono{font_size: 8.5}
        }
        draw_bg +: {
            pixel: fn() {
                let a = 0.08 * self.hover + 0.16 * self.down
                return vec4(vec3(1.0) * a, a)
            }
        }
    }

    let BarField = TextInput{
        width: Fill
        height: Fit
        padding: Inset{left: 4 right: 4 top: 2 bottom: 2}
        draw_text +: {
            color: mod.look.text_hi
            color_hover: uniform(mod.look.text_hi)
            color_focus: uniform(mod.look.text_hi)
            color_down: uniform(mod.look.text_hi)
            color_empty: uniform(mod.look.dim)
            color_empty_hover: uniform(mod.look.dim)
            color_empty_focus: uniform(mod.look.dim)
            text_style: mod.look.mono{font_size: 8.5}
        }
        draw_cursor +: { color: mod.look.agent }
        draw_selection +: {
            color: mod.look.agent_select
            color_hover: mod.look.agent_select
            color_focus: mod.look.agent_select
        }
        draw_bg +: {
            color: #0000
            color_hover: #0000
            color_focus: #0000
            color_empty: #0000
            color_empty_hover: #0000
            color_empty_focus: #0000
            border_size: 0.0
        }
    }

    /// The floating bars over the code (find, go to line): a raised plate
    /// in a chamfered hairline frame.
    let FloatBar = View{
        height: Fit
        flow: Right
        spacing: 2
        align: Align{y: 0.5}
        padding: Inset{left: 6 right: 3 top: 3 bottom: 3}
        show_bg: true
        draw_bg +: {
            color: mod.look.raised
            ink: uniform(mod.look.hair_hi)
            pixel: fn() {
                let p = self.pos * self.rect_size
                let px = 1.0 / max(self.draw_pass.dpi_factor, 0.5)
                let c = self.rect_size * 0.5
                let d = Finish.sd_chamfer(p, c, c - vec2(0.5, 0.5), 4.0)
                let edge = Finish.band(d, 0.0, px, px)
                let fill = Finish.cover(d, px)
                let col = mix(self.color, self.ink, edge)
                let a = max(fill * 0.96, edge)
                return vec4(col.rgb * a, a)
            }
        }
    }

    /// SOURCE / FINAL over a Markdown file: the key of the view shown is lit.
    let ModeKey = BarKey{
        draw_text +: {
            on: instance(0.0)
            get_color: fn() {
                return mix(mod.look.meta, mod.look.text_hi, max(self.on, self.hover))
            }
        }
    }

    /// A key of the format toolbar over a Markdown file's final view: a
    /// framed key, washed and lit in the accent while the caret stands in
    /// what it makes.
    let FormatKey = ButtonFlat{
        height: 24
        padding: Inset{left: 8 right: 8 top: 0 bottom: 0}
        margin: 0
        draw_text +: {
            on: instance(0.0)
            text_style: mod.look.mono{font_size: 9.5}
            get_color: fn() {
                return mix(mod.look.text, mod.look.text_hi, max(self.on, self.hover))
            }
        }
        draw_bg +: {
            on: instance(0.0)
            ink: uniform(mod.look.meta)
            lit: uniform(mod.look.agent)
            pixel: fn() {
                let p = self.pos * self.rect_size
                let px = 1.0 / max(self.draw_pass.dpi_factor, 0.5)
                let c = self.rect_size * 0.5
                let d = Finish.sd_chamfer(p, c, c - vec2(0.5, 0.5), 3.0)
                let edge = Finish.band(d, 0.0, px, px)
                let fill = Finish.cover(d, px)
                let col = mix(self.ink.rgb, self.lit.rgb, self.on)
                let wash = 0.06 + 0.12 * self.hover + 0.22 * self.down + 0.14 * self.on
                let a = clamp(fill * wash + edge * (0.4 + 0.6 * max(self.hover, self.on)), 0.0, 1.0)
                return vec4(col * a, a)
            }
        }
    }

    /// The gap between groups of format keys.
    let FormatGap = View{ width: 10 height: 24 }

    /// The code palette, tuned to the neon pair: the source view's and the
    /// final view's code blocks colour tokens the same.
    let SyntaxColors = TokenColors{
        whitespace: #x2a3440
        delimiter: #x8a97a8
        delimiter_highlight: #xeaf2f8
        unknown: #xc3cdd8
        branch_keyword: #xff7ab4
        constant: #xc6ef8e
        identifier: #xc3cdd8
        macro_identifier: #xb39dff
        attribute: #xb39dff
        loop_keyword: #xff7ab4
        number: #xc6ef8e
        other_keyword: #x5fdcea
        punctuator: #x7d8a9a
        string: #xffcf73
        function: #xeaf2f8
        typename: #x7fe6c8
        comment: #x506273
    }

    let Count = BarText{
        padding: Inset{left: 4 right: 4}
        draw_text +: {
            color: mod.look.meta
            text_style: mod.look.mono{font_size: 8.0}
        }
    }

    mod.widgets.FileEditor = set_type_default() do mod.widgets.FileEditorBase{
        width: Fill
        height: Fill
        flow: Down

        // "<file> changed on disk   [Reload] [Keep mine]": over a dirty
        // file whose disk copy moved. Click it, then r / k.
        disk_bar := View{
            visible: false
            width: Fill
            height: 24
            flow: Right
            spacing: 6
            align: Align{y: 0.5}
            padding: Inset{left: 10 right: 6}
            show_bg: true
            draw_bg +: {
                color: mod.look.change
                hair: uniform(mod.look.hair_hi)
                pixel: fn() {
                    let p = self.pos * self.rect_size
                    let px = 1.0 / max(self.draw_pass.dpi_factor, 0.5)
                    let bar = 1.0 - step(2.0, p.x)
                    let line = 1.0 - step(px, self.rect_size.y - p.y)
                    let wash = vec4(self.color.rgb, 0.07)
                    let c = mix(mix(wash, vec4(self.color.rgb, 0.9), bar), self.hair, line)
                    return vec4(c.rgb * c.a, c.a)
                }
            }
            disk_text := BarText{
                draw_text +: { color: mod.look.change }
            }
            disk_keys := BarText{
                draw_text +: {
                    color: mod.look.meta
                    text_style: mod.look.mono{font_size: 7.5}
                }
            }
            View{ width: Fill height: 1 }
            reload := BarKey{ text: "Reload  r" }
            keep := BarKey{ text: "Keep mine  k" }
        }

        // Over a Markdown file: which view of it shows.
        mode_bar := View{
            visible: false
            width: Fill
            height: 22
            flow: Right
            spacing: 4
            align: Align{x: 1.0 y: 0.5}
            padding: Inset{left: 10 right: 8}
            print_note := BarText{
                draw_text +: { color: mod.look.dim }
            }
            print_key := ModeKey{ text: "PRINT" }
            pdf_key := ModeKey{ text: "PDF" }
            View{ width: 10 height: 1 }
            mode_keys := BarText{
                text: "⌘/"
                draw_text +: {
                    color: mod.look.dim
                    text_style: mod.look.mono{font_size: 7.5}
                }
            }
            source_mode := ModeKey{ text: "SOURCE" }
            final_mode := ModeKey{ text: "FINAL" }
        }

        // Over a Markdown file's final view: the format toolbar. Its keys
        // light for what the caret stands in and wrap to more rows when the
        // panel narrows.
        format_bar := View{
            visible: false
            width: Fill
            height: Fit
            flow: Right{wrap: true}
            spacing: 3
            align: Align{y: 0.5}
            padding: Inset{left: 10 right: 10 top: 5 bottom: 5}
            show_bg: true
            draw_bg +: {
                color: mod.look.raised
                hair: uniform(mod.look.hair_hi)
                pixel: fn() {
                    let p = self.pos * self.rect_size
                    let px = 1.0 / max(self.draw_pass.dpi_factor, 0.5)
                    let line = 1.0 - step(px, self.rect_size.y - p.y)
                    let c = mix(self.color, self.hair, line)
                    return vec4(c.rgb * c.a, c.a)
                }
            }
            fmt_text := FormatKey{ text: "¶" }
            fmt_h1 := FormatKey{ text: "H1" }
            fmt_h2 := FormatKey{ text: "H2" }
            fmt_h3 := FormatKey{ text: "H3" }
            fmt_h4 := FormatKey{ text: "H4" }
            fmt_h5 := FormatKey{ text: "H5" }
            fmt_h6 := FormatKey{ text: "H6" }
            FormatGap{}
            fmt_strong := FormatKey{ text: "B" }
            fmt_emphasis := FormatKey{ text: "I" }
            fmt_strike := FormatKey{ text: "S" }
            fmt_code := FormatKey{ text: "`" }
            fmt_link := FormatKey{ text: "link" }
            FormatGap{}
            fmt_bullet := FormatKey{ text: "•" }
            fmt_numbered := FormatKey{ text: "1." }
            fmt_task := FormatKey{ text: "[ ]" }
            fmt_quote := FormatKey{ text: ">" }
            fmt_block := FormatKey{ text: "```" }
            FormatGap{}
            fmt_table := FormatKey{ text: "table" }
            fmt_row_add := FormatKey{ text: "+row" }
            fmt_row_remove := FormatKey{ text: "-row" }
            fmt_column_add := FormatKey{ text: "+col" }
            fmt_column_remove := FormatKey{ text: "-col" }
        }

        body := View{
            width: Fill
            height: Fill
            flow: Overlay

            code_box := View{
                width: Fill
                height: Fill
                code := CodeView{
                    editor +: {
                        height: Fill
                        read_only: false
                        word_wrap: false
                        show_gutter: true
                        empty_page_at_end: true
                        pad_left_top: vec2(6.0, 6.0)
                        draw_bg +: { color: #0000 }
                        draw_text +: { text_style: mod.look.mono{font_size: 8.5} }
                        draw_gutter +: {
                            text_style: mod.look.mono{font_size: 8.0}
                            color: mod.look.dim
                        }
                        draw_indent_guide +: { color: #x18202a }
                        draw_find_match +: { color: mod.look.agent }
                        draw_find_current +: { color: mod.look.agent }
                        draw_line_wash +: { color: #xffbe4d1c }
                        draw_cursor +: { color: mod.look.agent }
                        draw_cursor_bg +: {
                            pixel: fn() {
                                return vec4(0.0)
                            }
                        }
                        draw_selection +: {
                            sel: uniform(mod.look.agent_select)
                            pixel: fn() {
                                let sdf = Sdf2d.viewport(self.rect_pos + self.pos * self.rect_size)
                                sdf.box(self.rect_pos.x, self.rect_pos.y, self.rect_size.x, self.rect_size.y, 1.0)
                                if self.prev_w > 0.0 {
                                    sdf.box(self.prev_x, self.rect_pos.y - self.rect_size.y, self.prev_w, self.rect_size.y, 1.0)
                                    sdf.gloop(2.0)
                                }
                                if self.next_w > 0.0 {
                                    sdf.box(self.next_x, self.rect_pos.y + self.rect_size.y, self.next_w, self.rect_size.y, 1.0)
                                    sdf.gloop(2.0)
                                }
                                let c = vec4(self.sel.rgb, self.sel.a * (0.55 + 0.45 * self.focus))
                                return sdf.fill(c) * self.content_opacity
                            }
                        }
                        token_colors: SyntaxColors
                    }
                    find_bar: FloatBar{
                        width: 340
                        query := BarField{ empty_text: "find" }
                        count := Count{}
                        prev := BarGlyph{ text: "↑" }
                        next := BarGlyph{ text: "↓" }
                        close := BarGlyph{ text: "×" }
                    }
                    goto_bar: FloatBar{
                        width: 200
                        BarText{
                            text: "go to"
                            draw_text +: { color: mod.look.meta text_style: mod.look.mono{font_size: 8.0} }
                        }
                        line := BarField{ empty_text: "line[:col]" }
                        hint := Count{ draw_text +: { color: mod.look.bad } }
                    }
                    find_open +: {
                        open +: { draw_icon +: { color: mod.look.meta } }
                    }
                }
            }

            // A Markdown file as it reads, edited in place.
            final_box := View{
                visible: false
                width: Fill
                height: Fill
                flow: Overlay
                align: Align{x: 1.0 y: 0.0}
                md := MarkdownEditor{
                    draw_caret +: { color: mod.look.agent }
                    token_colors: SyntaxColors
                    list +: {
                        Row := Markdown{
                            width: Fill
                            height: Fit
                            padding: Inset{left: 28 right: 28 top: 0 bottom: 0}
                            host_selection: true
                            inline_links: true
                            use_math_widget: true
                            body: ""
                            inline_math := MathView{inline: true font_size: theme.font_size_p color: mod.look.text}
                            display_math := MathView{width: Fill font_size: theme.font_size_p color: mod.look.text}
                            font_color: mod.look.text
                            link_color: mod.look.agent
                            draw_text +: { color: mod.look.text }
                            draw_selection +: { color: mod.look.agent_select }
                            draw_match +: { color: mod.look.agent wash: 0.22 }
                            draw_block +: {
                                line_color: mod.look.hair_hi
                                sep_color: mod.look.hair
                                quote_bg_color: mod.look.agent_wash
                                quote_fg_color: mod.look.agent
                                code_color: mod.look.agent_wash
                                table_header_bg_color: mod.look.raised
                                table_border_color: mod.look.hair
                            }
                        }
                    }
                }
                // Cmd/Ctrl+K: the link's destination. Enter applies it (an
                // empty field removes the link), Escape closes.
                link_bar := FloatBar{
                    visible: false
                    width: 340
                    margin: Inset{top: 6 right: 18}
                    BarText{
                        text: "link"
                        draw_text +: { color: mod.look.meta text_style: mod.look.mono{font_size: 8.0} }
                    }
                    link_url := BarField{ empty_text: "url (empty removes the link)" }
                    link_close := BarGlyph{ text: "×" }
                }
                // A double-click on a picture: its description and its file.
                // Enter in either field applies both, Escape closes.
                picture_bar := FloatBar{
                    visible: false
                    width: 480
                    margin: Inset{top: 6 right: 18}
                    BarText{
                        text: "picture"
                        draw_text +: { color: mod.look.meta text_style: mod.look.mono{font_size: 8.0} }
                    }
                    picture_alt := BarField{ empty_text: "description" }
                    picture_src := BarField{ empty_text: "file or url" }
                    picture_close := BarGlyph{ text: "×" }
                }
                // Cmd/Ctrl+F: the document's matches washed where the view
                // shows them, the current one selected. Enter steps on
                // (Shift+Enter back), Escape closes.
                final_find := FloatBar{
                    visible: false
                    width: 340
                    margin: Inset{top: 6 right: 18}
                    find_query := BarField{ empty_text: "find" }
                    find_count := Count{}
                    find_prev := BarGlyph{ text: "↑" }
                    find_next := BarGlyph{ text: "↓" }
                    find_close := BarGlyph{ text: "×" }
                }
            }

            // Binary, too large, unreadable: a line instead of the text.
            notice := View{
                visible: false
                width: Fill
                height: Fill
                align: Align{x: 0.5 y: 0.4}
                notice_text := BarText{
                    draw_text +: { color: mod.look.meta }
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum FileEditorAction {
    /// The dirty mark changed.
    Dirty(bool),
    /// The caret moved (1-based line and column), for the status bar.
    Caret { line: u32, col: u32 },
    Saved,
    #[default]
    None,
}

/// What a file looked like on disk when it was last looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    mtime: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        Stamp { mtime: meta.modified().ok(), len: meta.len() }
    }
}

/// How the file's bytes map to the editor's text: line ends and a BOM come
/// back on save as they were.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextFormat {
    pub crlf: bool,
    pub bom: bool,
}

/// Bytes on disk to the editor's text (LF line ends, no BOM) and the format
/// to write it back in; `Err` with the notice to show for a file that is
/// not text.
pub fn decode_text(bytes: &[u8]) -> Result<(String, TextFormat), String> {
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0) {
        return Err("binary file: not shown".to_string());
    }
    let (bytes, bom) = match bytes.strip_prefix(b"\xEF\xBB\xBF") {
        Some(rest) => (rest, true),
        None => (bytes, false),
    };
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8 text: not shown".to_string())?;
    let lf = text.matches('\n').count();
    let crlf_count = text.matches("\r\n").count();
    let crlf = lf > 0 && crlf_count * 2 >= lf;
    let text = if crlf_count > 0 { text.replace("\r\n", "\n") } else { text.to_string() };
    Ok((text, TextFormat { crlf, bom }))
}

/// The editor's text back to the bytes for disk, in the file's format.
pub fn encode_text(text: &str, format: TextFormat) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 3);
    if format.bom {
        out.extend_from_slice(b"\xEF\xBB\xBF");
    }
    if format.crlf {
        out.extend_from_slice(text.replace('\n', "\r\n").as_bytes());
    } else {
        out.extend_from_slice(text.as_bytes());
    }
    out
}

/// The extension of a `/`-separated path's file name, if any.
fn extension(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    name.rsplit_once('.').map(|(_, ext)| ext).filter(|_| !name.starts_with('.') || name.matches('.').count() > 1)
}

/// FNV-1a over the bytes: tells a touched file from a changed one.
fn bytes_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &b in bytes {
        hash = (hash ^ b as u64).wrapping_mul(0x100000001b3);
    }
    hash
}

/// Write `bytes` to `path` atomically: a temp file in the same folder
/// (keeping the old file's permissions), then a rename over it. A symlink is
/// followed, so the link stays a link.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target.parent().unwrap_or(Path::new("."));
    let name = target.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let temp = dir.join(format!(".{name}.save-{}", std::process::id()));
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if let Ok(meta) = std::fs::metadata(&target) {
            std::fs::set_permissions(&temp, meta.permissions())?;
        }
        std::fs::rename(&temp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// The bar over the code when the disk copy moved under edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DiskConflict {
    #[default]
    None,
    Changed,
    Deleted,
}

/// What a worker read and prepared.
enum LoadBody {
    Text { prepared: PreparedDocument, view: PreparedView, format: TextFormat },
    Notice(String),
}

struct Load {
    generation: u64,
    stamp: Option<Stamp>,
    hash: u64,
    body: LoadBody,
}

fn load_file(abs: &Path, rel: &str) -> (Option<Stamp>, u64, LoadBody) {
    let meta = match std::fs::metadata(abs) {
        Ok(meta) => meta,
        Err(e) => return (None, 0, LoadBody::Notice(format!("cannot read {rel}: {e}"))),
    };
    let stamp = Some(Stamp::of(&meta));
    if meta.len() > MAX_FILE {
        let note = format!("{rel} is {} MB: too large to edit here", meta.len() / (1024 * 1024));
        return (stamp, 0, LoadBody::Notice(note));
    }
    let bytes = match std::fs::read(abs) {
        Ok(bytes) => bytes,
        Err(e) => return (stamp, 0, LoadBody::Notice(format!("cannot read {rel}: {e}"))),
    };
    let hash = bytes_hash(&bytes);
    match decode_text(&bytes) {
        Ok((text, format)) => {
            let prepared = CodeDocument::prepare_for_path(rel, text.as_str().into());
            let view = CodeSession::prepare_view(&prepared, None);
            (stamp, hash, LoadBody::Text { prepared, view, format })
        }
        Err(note) => (stamp, hash, LoadBody::Notice(note)),
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct FileEditor {
    #[deref]
    view: View,
    #[rust]
    root: PathBuf,
    #[rust]
    path: Option<String>,
    #[rust]
    dirty: bool,
    /// The document's digest when it last matched the disk (None: never, a
    /// file kept after it was deleted).
    #[rust]
    saved_digest: Option<u64>,
    /// The document version `dirty` was computed for.
    #[rust]
    checked_version: u64,
    #[rust]
    format: TextFormat,
    /// The bytes the buffer's baseline came from (loaded or saved).
    #[rust]
    disk_hash: u64,
    /// The file's stamp when it was last looked at.
    #[rust]
    seen_stamp: Option<Stamp>,
    #[rust]
    conflict: DiskConflict,
    /// The text is shown (not a notice, not loading).
    #[rust]
    ready: bool,
    #[rust]
    loading: Option<Receiver<Load>>,
    #[rust]
    generation: u64,
    /// The load in flight is a reload (keep caret and scroll).
    #[rust]
    reloading: bool,
    #[rust]
    pending_goto: Option<(u32, Option<u32>)>,
    /// Agent lines (0-based ranges) to light once the reload lands.
    #[rust]
    pending_washes: Vec<std::ops::Range<usize>>,
    #[rust]
    washes: Vec<(std::ops::Range<usize>, Instant)>,
    #[rust]
    wash_frame: NextFrame,
    #[rust]
    focus_pending: bool,
    #[rust]
    had_focus: bool,
    #[rust]
    caret: (u32, u32),
    #[rust]
    poll: Timer,
    #[rust(true)]
    window_active: bool,
    /// The build and run errors marked in the text (underlined, the message
    /// after the line), and the run manager's generation they were read at.
    #[rust]
    marked: Vec<Diagnostic>,
    #[rust]
    marks_seen: u64,
    /// The Markdown file shows as it reads (FINAL), not as source.
    #[rust]
    final_view: bool,
    /// The load generation whose document the final view shows.
    #[rust]
    final_generation: u64,
    /// The format keys lit, a bit per key of `FORMAT_KEYS`.
    #[rust]
    format_lit: u32,
    /// The link bar just opened: its field takes the keyboard once drawn.
    #[rust]
    link_focus_pending: bool,
    /// The picture bar just opened: its description takes the keyboard.
    #[rust]
    picture_focus_pending: bool,
    /// The final view's find bar just opened: its query takes the keyboard.
    #[rust]
    find_focus_pending: bool,
    /// Where the pages being made go.
    #[rust]
    print_to: Option<PrintTo>,
    /// The PDF being written to a file, and its name.
    #[rust]
    pdf_write: Option<(TaskHandle<std::io::Result<()>>, String)>,
    /// The system print sheet this editor opened.
    #[rust]
    print_id: Option<PrintId>,
}

/// Where a Markdown file's pages go.
#[derive(Clone, Debug)]
enum PrintTo {
    /// The system print sheet.
    Printer,
    /// A PDF file.
    File(PathBuf),
}

/// What a key of the format bar does.
#[derive(Clone, Copy, Debug)]
enum Format {
    Block(BlockStyle),
    Mark(Mark),
    Link,
    Table(TableEdit),
}

/// The format bar's keys and what each does.
const FORMAT_KEYS: &[(&[LiveId], Format)] = &[
    (ids!(fmt_text), Format::Block(BlockStyle::Paragraph)),
    (ids!(fmt_h1), Format::Block(BlockStyle::Heading(1))),
    (ids!(fmt_h2), Format::Block(BlockStyle::Heading(2))),
    (ids!(fmt_h3), Format::Block(BlockStyle::Heading(3))),
    (ids!(fmt_h4), Format::Block(BlockStyle::Heading(4))),
    (ids!(fmt_h5), Format::Block(BlockStyle::Heading(5))),
    (ids!(fmt_h6), Format::Block(BlockStyle::Heading(6))),
    (ids!(fmt_strong), Format::Mark(Mark::Strong)),
    (ids!(fmt_emphasis), Format::Mark(Mark::Emphasis)),
    (ids!(fmt_strike), Format::Mark(Mark::Strikethrough)),
    (ids!(fmt_code), Format::Mark(Mark::Code)),
    (ids!(fmt_link), Format::Link),
    (ids!(fmt_bullet), Format::Block(BlockStyle::Bullet)),
    (ids!(fmt_numbered), Format::Block(BlockStyle::Numbered)),
    (ids!(fmt_task), Format::Block(BlockStyle::Task)),
    (ids!(fmt_quote), Format::Block(BlockStyle::Quote)),
    (ids!(fmt_block), Format::Block(BlockStyle::Code)),
    (ids!(fmt_table), Format::Table(TableEdit::Insert)),
    (ids!(fmt_row_add), Format::Table(TableEdit::RowBelow)),
    (ids!(fmt_row_remove), Format::Table(TableEdit::DeleteRow)),
    (ids!(fmt_column_add), Format::Table(TableEdit::ColumnRight)),
    (ids!(fmt_column_remove), Format::Table(TableEdit::DeleteColumn)),
];

/// A link's path as a project path: relative to the folder of `file` (a
/// project path), or from the project root with a leading `/`. None when
/// it climbs out of the project.
fn link_path(file: &str, link: &str) -> Option<String> {
    let mut parts: Vec<&str> = if link.starts_with('/') {
        Vec::new()
    } else {
        let mut folder: Vec<&str> = file.split('/').collect();
        folder.pop();
        folder
    };
    for part in link.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

impl FileEditor {
    pub fn open(&mut self, cx: &mut Cx, root: &Path, rel: &str) {
        self.root = root.to_path_buf();
        self.path = Some(rel.to_string());
        self.follow_folder(cx);
        self.ready = false;
        self.saved_digest = None;
        self.conflict = DiskConflict::None;
        self.set_dirty(cx, false);
        self.start_load(cx, false);
        if self.poll.is_empty() {
            self.poll = cx.start_interval(POLL_SECONDS);
        }
    }

    /// The file (or a folder above it) was renamed: follow it, keeping the
    /// buffer, caret, scroll, dirty state and undo; the renamed file's stamp
    /// is the new baseline (no reload), and a new extension re-highlights.
    pub fn moved_to(&mut self, cx: &mut Cx, root: &Path, rel: &str) {
        let old_ext = self.path.as_deref().and_then(extension).map(str::to_string);
        self.root = root.to_path_buf();
        self.path = Some(rel.to_string());
        self.follow_folder(cx);
        if let Some(abs) = self.abs() {
            self.seen_stamp = std::fs::metadata(&abs).ok().map(|m| Stamp::of(&m));
        }
        if self.conflict == DiskConflict::Deleted {
            self.set_conflict(cx, DiskConflict::None);
        }
        if old_ext.as_deref() != extension(rel) {
            if !self.is_markdown() {
                self.set_final_view(cx, false);
            }
            self.show_mode(cx);
            if let Some(view) = self.code(cx).borrow::<CodeView>() {
                if let Some(session) = view.session.as_ref() {
                    session.document().set_language_for_path(rel);
                }
            }
            self.view.redraw(cx);
        }
    }

    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    fn abs(&self) -> Option<PathBuf> {
        Some(self.root.join(self.path.as_ref()?))
    }

    /// The final view knows the document's file: it reads the document's
    /// relative images from its folder, and any picture inside the workspace.
    fn follow_folder(&self, cx: &mut Cx) {
        let abs = self.abs();
        let md = self.md(cx);
        let Some(mut md) = md.borrow_mut::<MarkdownEditor>() else { return };
        md.set_picture_root(cx, Some(&self.root));
        md.set_file(cx, abs.as_deref());
    }

    fn code(&self, cx: &mut Cx) -> WidgetRef {
        self.view.widget(cx, ids!(code))
    }

    fn md(&self, cx: &mut Cx) -> WidgetRef {
        self.view.widget(cx, ids!(md))
    }

    /// A Markdown file: it has a final view.
    fn is_markdown(&self) -> bool {
        self.path
            .as_deref()
            .and_then(extension)
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "md" | "markdown" | "mdown" | "mkd"))
    }

    /// The final view shows this load's document (attaching it if not).
    fn attach_final(&mut self, cx: &mut Cx) -> bool {
        let md = self.md(cx);
        let Some(mut md) = md.borrow_mut::<MarkdownEditor>() else { return false };
        if self.final_generation == self.generation && md.is_attached() {
            return true;
        }
        let code = self.code(cx);
        let Some(code_view) = code.borrow::<CodeView>() else { return false };
        let Some(session) = code_view.session.as_ref() else { return false };
        md.attach(cx, session.document().clone());
        self.final_generation = self.generation;
        true
    }

    /// Prints the Markdown file: to the system print sheet with `printer`
    /// where there is one, else to a PDF file the save dialog names first.
    fn start_print(&mut self, cx: &mut Cx, printer: bool) {
        if !self.is_markdown() || !self.ready || self.print_to.is_some() {
            return;
        }
        if printer && cx.can_print_pdf() {
            self.make_pages(cx, PrintTo::Printer);
            return;
        }
        let stem = self
            .path
            .as_deref()
            .and_then(|path| Path::new(path).file_stem())
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "document".to_string());
        let file = self.path.as_deref().map(|path| self.root.join(path));
        // Without a save dialog (Linux outside the WM) the PDF goes beside the file.
        let dialogs = cfg!(any(target_os = "macos", target_os = "windows", target_os = "ios"))
            || makepad_widgets::makepad_platform::hosted_by_window_manager();
        if !dialogs {
            if let Some(file) = file {
                self.make_pages(cx, PrintTo::File(file.with_extension("pdf")));
            }
            return;
        }
        let location = file.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        let mut dialog = FileDialog::new()
            .set_id(self.pdf_dialog_id())
            .set_title("Export PDF".to_string())
            .set_filename(format!("{stem}.pdf"))
            .add_filter("PDF".to_string(), vec!["pdf".to_string()]);
        if let Some(location) = location {
            dialog = dialog.set_location(location);
        }
        cx.open_save_file_dialog(dialog);
    }

    /// The file's name, a print job's title.
    fn file_title(&self) -> String {
        self.path
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn pdf_dialog_id(&self) -> LiveId {
        LiveId(live_id!(code_export_pdf).0 ^ self.widget_uid().0)
    }

    fn make_pages(&mut self, cx: &mut Cx, to: PrintTo) {
        if !self.attach_final(cx) {
            return;
        }
        let title = self.file_title();
        let started = self.md(cx).borrow_mut::<MarkdownEditor>().is_some_and(|mut md| md.print(cx, &title));
        if started {
            self.print_to = Some(to);
            self.print_note(cx, "pages…");
            self.view.redraw(cx);
        }
    }

    fn print_note(&mut self, cx: &mut Cx, text: &str) {
        self.view.label(cx, ids!(print_note)).set_text(cx, text);
    }

    /// The print job's progress, the save dialog's answer, the PDF's write
    /// and the print sheet's outcome. A finished job says nothing.
    fn handle_print(&mut self, cx: &mut Cx, event: &Event) {
        match event {
            Event::Actions(actions) => {
                let id = self.pdf_dialog_id();
                for action in actions.iter() {
                    if let Some(FileDialogAction::SaveFileSelected { id: answered, path }) = action.downcast_ref::<FileDialogAction>() {
                        if *answered == id {
                            self.make_pages(cx, PrintTo::File(path.clone()));
                        }
                    }
                }
            }
            Event::PrintResult(done) if Some(done.id) == self.print_id => {
                self.print_id = None;
                match &done.result {
                    PrintResult::Failed(why) => self.print_note(cx, &format!("print failed: {why}")),
                    PrintResult::Unsupported => self.print_note(cx, "no print dialog here: use PDF"),
                    PrintResult::Printed | PrintResult::Cancelled => self.print_note(cx, ""),
                }
            }
            Event::Signal => {
                if let Some(result) = self.pdf_write.as_mut().and_then(|(task, _)| task.try_take()) {
                    let name = self.pdf_write.take().map(|(_, name)| name).unwrap_or_default();
                    match result {
                        // Where it went, the one thing the person needs to know.
                        Ok(Ok(())) => {
                            self.print_note(cx, &format!("PDF: {name}"));
                            refresh_files(cx);
                        }
                        Ok(Err(error)) => self.print_note(cx, &format!("PDF not written: {error}")),
                        Err(error) => self.print_note(cx, &format!("PDF not written: {error:?}")),
                    }
                }
            }
            _ => {}
        }
        let update = self.md(cx).borrow_mut::<MarkdownEditor>().and_then(|mut md| md.print_event(cx, event));
        match update {
            Some(PrintUpdate::Progress { done, pages }) if pages > 0 => {
                self.print_note(cx, &format!("page {done} of {pages}"));
            }
            Some(PrintUpdate::Progress { .. }) | None => {}
            Some(PrintUpdate::Done(pdf)) => match self.print_to.take() {
                Some(PrintTo::Printer) => {
                    let title = self.file_title();
                    self.print_id = Some(cx.print_pdf(PrintJob { pdf, title }));
                    self.print_note(cx, "");
                }
                Some(PrintTo::File(path)) => {
                    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                    let job = move || {
                        let result = std::fs::write(&path, &pdf[..]);
                        SignalToUI::set_ui_signal();
                        result
                    };
                    match cx.task_pool().submit(Class::Background, job) {
                        Ok(task) => {
                            self.pdf_write = Some((task, name));
                            self.print_note(cx, "writing PDF…");
                        }
                        Err(error) => self.print_note(cx, &format!("PDF not written: {error}")),
                    }
                }
                None => self.print_note(cx, ""),
            },
            Some(PrintUpdate::Failed(why)) => {
                self.print_to = None;
                self.print_note(cx, &format!("print failed: {why}"));
            }
        }
    }

    /// Shows the file as it reads (`on`) or as source, keeping the caret and
    /// its height on screen.
    fn set_final_view(&mut self, cx: &mut Cx, on: bool) {
        let on = on && self.is_markdown() && self.ready;
        if on == self.final_view {
            self.show_mode(cx);
            return;
        }
        let code = self.code(cx);
        let md = self.md(cx);
        if on {
            let Some(code_view) = code.borrow::<CodeView>() else { return };
            let Some(session) = code_view.session.as_ref() else { return };
            let document = session.document().clone();
            let caret = session.selections()[session.last_added_selection_index().unwrap_or(0)].cursor.position;
            let view_y = code_view.editor.line_view_y(session, caret.line_index);
            drop(code_view);
            let Some(mut md) = md.borrow_mut::<MarkdownEditor>() else { return };
            if self.final_generation != self.generation || !md.is_attached() {
                md.attach(cx, document);
                self.final_generation = self.generation;
            }
            md.set_caret(cx, caret, view_y);
        } else {
            let Some((caret, view_y)) = md.borrow::<MarkdownEditor>().map(|md| (md.caret(), md.caret_view_y())) else { return };
            if let Some(mut code_view) = code.borrow_mut::<CodeView>() {
                if let Some(session) = code_view.session.as_ref() {
                    let caret = session.clamp_position(caret);
                    session.set_selection(caret, Affinity::Before, SelectionMode::Simple, NewGroup::Yes);
                }
                match view_y {
                    Some(y) => code_view.editor.place_line(cx, caret.line_index, y),
                    None => code_view.editor.center_line(cx, caret.line_index),
                }
            }
        }
        self.final_view = on;
        self.view.view(cx, ids!(code_box)).set_visible(cx, !on);
        self.view.view(cx, ids!(final_box)).set_visible(cx, on);
        self.show_mode(cx);
        self.focus(cx);
        self.emit_caret(cx);
    }

    /// The SOURCE / FINAL keys: shown over a Markdown file, the key of the
    /// view on screen lit.
    fn show_mode(&mut self, cx: &mut Cx) {
        let markdown = self.is_markdown() && self.ready;
        self.view.view(cx, ids!(mode_bar)).set_visible(cx, markdown);
        self.view.view(cx, ids!(format_bar)).set_visible(cx, markdown && self.final_view);
        if !self.final_view {
            self.view.view(cx, ids!(link_bar)).set_visible(cx, false);
            self.view.view(cx, ids!(picture_bar)).set_visible(cx, false);
            self.view.view(cx, ids!(final_find)).set_visible(cx, false);
            if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
                md.close_find(cx);
            }
        }
        for (path, lit) in [(ids!(source_mode), !self.final_view), (ids!(final_mode), self.final_view)] {
            let on = if lit { 1.0 } else { 0.0 };
            let mut key = self.view.button(cx, path);
            script_apply_eval!(cx, key, { draw_text +: { on: #(on) } });
        }
    }

    /// Lights the format keys of what the caret stands in. Only the keys
    /// that change are touched.
    fn light_format_keys(&mut self, cx: &mut Cx) {
        if !self.final_view {
            return;
        }
        let Some(state) = self.md(cx).borrow::<MarkdownEditor>().map(|md| md.format_state()) else { return };
        let mut lit = 0u32;
        for (bit, (_, format)) in FORMAT_KEYS.iter().enumerate() {
            let on = match *format {
                Format::Block(BlockStyle::Quote) => state.quote,
                Format::Block(style) => state.block == Some(style),
                Format::Mark(mark) => state.marks.contains(&mark),
                Format::Link => state.link,
                Format::Table(TableEdit::Insert) => state.table,
                Format::Table(_) => false,
            };
            if on {
                lit |= 1 << bit;
            }
        }
        let changed = lit ^ self.format_lit;
        self.format_lit = lit;
        for (bit, (path, _)) in FORMAT_KEYS.iter().enumerate() {
            if changed & (1 << bit) != 0 {
                let on = if lit & (1 << bit) != 0 { 1.0 } else { 0.0 };
                let mut key = self.view.button(cx, *path);
                script_apply_eval!(cx, key, { draw_text +: { on: #(on) } draw_bg +: { on: #(on) } });
            }
        }
    }

    /// The format keys and the link bar: what they do to the final view.
    fn handle_format(&mut self, cx: &mut Cx, actions: &Actions) {
        if !self.final_view {
            return;
        }
        for (path, format) in FORMAT_KEYS {
            if self.view.button(cx, *path).clicked(actions) {
                self.apply_format(cx, *format);
            }
        }
        let input = self.view.text_input(cx, ids!(link_url));
        if let Some((url, _)) = input.returned(actions) {
            if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
                md.set_link(cx, Some(&url));
            }
            self.close_link_bar(cx);
        } else if input.escaped(actions) || self.view.button(cx, ids!(link_close)).clicked(actions) {
            self.close_link_bar(cx);
        }
        let alt = self.view.text_input(cx, ids!(picture_alt));
        let src = self.view.text_input(cx, ids!(picture_src));
        if alt.returned(actions).is_some() || src.returned(actions).is_some() {
            let (alt, src) = (alt.text(), src.text());
            if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
                md.set_picture(cx, &alt, &src);
            }
            self.close_picture_bar(cx);
        } else if alt.escaped(actions) || src.escaped(actions) || self.view.button(cx, ids!(picture_close)).clicked(actions) {
            self.close_picture_bar(cx);
        }
        let query = self.view.text_input(cx, ids!(find_query));
        let mut step = 0;
        if let Some(text) = query.changed(actions) {
            if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
                md.set_find(cx, &text);
            }
            self.show_find_count(cx);
        }
        if let Some((_, modifiers)) = query.returned(actions) {
            step = if modifiers.shift { -1 } else { 1 };
            // A single-line field lets go of the keyboard on Enter; the
            // next Enter steps again.
            if let Some(mut input) = query.borrow_mut() {
                input.take_key_focus(cx);
            }
        }
        if self.view.button(cx, ids!(find_next)).clicked(actions) {
            step = 1;
        } else if self.view.button(cx, ids!(find_prev)).clicked(actions) {
            step = -1;
        }
        if step != 0 {
            if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
                md.find_step(cx, step);
            }
            self.show_find_count(cx);
        }
        if query.escaped(actions) || self.view.button(cx, ids!(find_close)).clicked(actions) {
            self.close_final_find(cx);
        }
        if let Some(TextInputAction::KeyDownUnhandled(KeyEvent { key_code: KeyCode::KeyF, modifiers, .. })) =
            actions.filter_widget_actions_cast::<TextInputAction>(query.widget_uid()).last()
        {
            if modifiers.is_primary() {
                if let Some(mut input) = query.borrow_mut() {
                    input.select_all(cx);
                }
            }
        }
    }

    /// The final view's find bar: its query the selection (when on one
    /// line) or the last one, searched at once.
    fn open_final_find(&mut self, cx: &mut Cx) {
        self.view.view(cx, ids!(link_bar)).set_visible(cx, false);
        self.view.view(cx, ids!(picture_bar)).set_visible(cx, false);
        self.view.view(cx, ids!(final_find)).set_visible(cx, true);
        let input = self.view.text_input(cx, ids!(find_query));
        if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
            let query = md.find_seed().unwrap_or_else(|| input.text());
            input.set_text(cx, &query);
            md.set_find(cx, &query);
        }
        self.show_find_count(cx);
        self.emit_caret(cx);
        self.find_focus_pending = true;
        self.focus_pending = false;
        self.view.redraw(cx);
    }

    fn close_final_find(&mut self, cx: &mut Cx) {
        self.view.view(cx, ids!(final_find)).set_visible(cx, false);
        if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
            md.close_find(cx);
        }
        self.focus(cx);
    }

    /// "3 of 12" (or "No results") beside the query.
    fn show_find_count(&mut self, cx: &mut Cx) {
        let count = self.md(cx).borrow::<MarkdownEditor>().and_then(|md| md.find_count());
        let text = match count {
            Some((Some(current), total)) => format!("{} of {total}", current + 1),
            Some((None, _)) => "No results".to_string(),
            None => String::new(),
        };
        self.view.widget(cx, ids!(find_count)).set_text(cx, &text);
    }

    fn apply_format(&mut self, cx: &mut Cx, format: Format) {
        let md = self.md(cx);
        let Some(mut editor) = md.borrow_mut::<MarkdownEditor>() else { return };
        match format {
            Format::Block(style) => editor.set_block_style(cx, style),
            Format::Mark(mark) => editor.toggle_mark(cx, mark),
            Format::Table(edit) => {
                editor.edit_table(cx, edit);
            }
            Format::Link => {
                let url = editor.link_at_caret();
                drop(editor);
                self.open_link_bar(cx, url);
                return;
            }
        }
        drop(editor);
        self.focus(cx);
    }

    /// The link bar, its field holding `url` (all of it selected once the
    /// bar is drawn and the field takes the keyboard).
    fn open_link_bar(&mut self, cx: &mut Cx, url: Option<String>) {
        self.close_final_find(cx);
        self.view.view(cx, ids!(picture_bar)).set_visible(cx, false);
        self.view.view(cx, ids!(link_bar)).set_visible(cx, true);
        self.view.text_input(cx, ids!(link_url)).set_text(cx, url.as_deref().unwrap_or(""));
        self.link_focus_pending = true;
        self.focus_pending = false;
        self.view.redraw(cx);
    }

    fn close_link_bar(&mut self, cx: &mut Cx) {
        self.view.view(cx, ids!(link_bar)).set_visible(cx, false);
        self.focus(cx);
    }

    /// The picture bar, holding the picture's description and file (the
    /// description selected once the bar is drawn and takes the keyboard).
    fn open_picture_bar(&mut self, cx: &mut Cx, alt: &str, src: &str) {
        self.close_final_find(cx);
        self.view.view(cx, ids!(link_bar)).set_visible(cx, false);
        self.view.view(cx, ids!(picture_bar)).set_visible(cx, true);
        self.view.text_input(cx, ids!(picture_alt)).set_text(cx, alt);
        self.view.text_input(cx, ids!(picture_src)).set_text(cx, src);
        self.picture_focus_pending = true;
        self.focus_pending = false;
        self.view.redraw(cx);
    }

    fn close_picture_bar(&mut self, cx: &mut Cx) {
        self.view.view(cx, ids!(picture_bar)).set_visible(cx, false);
        self.focus(cx);
    }

    /// Follows a link Cmd/Ctrl+clicked in the final view: `#anchor` to its
    /// heading, a URL with a scheme to the system's handler, a path to its
    /// file in a tab.
    fn follow_link(&mut self, cx: &mut Cx, url: &str) {
        if let Some(anchor) = url.strip_prefix('#') {
            if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
                md.go_to_anchor(cx, anchor);
            }
            return;
        }
        let scheme = url.split_once(':').is_some_and(|(scheme, _)| {
            scheme.len() > 1 && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        });
        if scheme {
            cx.open_url(url, OpenUrlInPlace::No);
            return;
        }
        let path = url.split(['#', '?']).next().unwrap_or("");
        let Some(file) = self.path.as_deref() else { return };
        if let Some(path) = link_path(file, path) {
            cx.widget_action(self.widget_uid(), IdeAction::OpenFile { path, line: None, col: None });
        }
    }

    pub fn save(&mut self, cx: &mut Cx) -> std::io::Result<()> {
        let Some(abs) = self.abs() else { return Ok(()) };
        if !self.ready {
            return Ok(());
        }
        let code = self.code(cx);
        let Some(view) = code.borrow::<CodeView>() else { return Ok(()) };
        let Some(session) = view.session.as_ref() else { return Ok(()) };
        let text = session.document().as_text().to_string();
        let digest = session.document().digest();
        drop(view);
        let bytes = encode_text(&text, self.format);
        if let Err(e) = write_atomic(&abs, &bytes) {
            log!("code: could not save {}: {e}", abs.display());
            return Err(e);
        }
        self.disk_hash = bytes_hash(&bytes);
        self.seen_stamp = std::fs::metadata(&abs).ok().map(|m| Stamp::of(&m));
        self.saved_digest = Some(digest);
        self.set_conflict(cx, DiskConflict::None);
        self.set_dirty(cx, false);
        cx.widget_action(self.widget_uid(), FileEditorAction::Saved);
        Ok(())
    }

    pub fn goto(&mut self, cx: &mut Cx, line: u32, col: Option<u32>) {
        if !self.ready {
            self.pending_goto = Some((line, col));
            return;
        }
        if let Some(mut view) = self.code(cx).borrow_mut::<CodeView>() {
            view.goto_line(cx, line as usize, col.map(|c| c as usize));
        }
        self.emit_caret(cx);
    }

    /// Look at the file on disk: a clean buffer follows it, a dirty one gets
    /// the bar. Only a stat unless the file's stamp moved.
    pub fn check_disk(&mut self, cx: &mut Cx) {
        let Some(abs) = self.abs() else { return };
        if self.loading.is_some() {
            return;
        }
        let meta = match std::fs::metadata(&abs) {
            Ok(meta) => meta,
            Err(_) => {
                if self.seen_stamp.is_some() || self.conflict == DiskConflict::Changed {
                    self.seen_stamp = None;
                    self.set_conflict(cx, DiskConflict::Deleted);
                }
                return;
            }
        };
        let stamp = Some(Stamp::of(&meta));
        if stamp == self.seen_stamp {
            return;
        }
        self.seen_stamp = stamp;
        let Ok(bytes) = std::fs::read(&abs) else { return };
        if bytes_hash(&bytes) == self.disk_hash {
            // Touched, or back as it was.
            if self.conflict != DiskConflict::None {
                self.set_conflict(cx, DiskConflict::None);
            }
            return;
        }
        if self.dirty {
            self.set_conflict(cx, DiskConflict::Changed);
        } else {
            self.start_load(cx, true);
        }
    }

    /// The agent changed the file: reload it (or show the bar over edits)
    /// and light these 1-based line ranges (inclusive) for a moment.
    pub fn agent_edited(&mut self, cx: &mut Cx, lines: &[(u32, u32)]) {
        self.pending_washes = lines
            .iter()
            .map(|&(a, b)| (a.max(1) as usize - 1)..(b.max(a).max(1) as usize))
            .collect();
        if self.dirty {
            self.set_conflict(cx, DiskConflict::Changed);
        } else {
            self.start_load(cx, true);
        }
    }

    /// Give the keyboard to the code (now, or on the first draw).
    pub fn focus(&mut self, cx: &mut Cx) {
        self.focus_pending = true;
        self.view.redraw(cx);
    }

    fn start_load(&mut self, cx: &mut Cx, reload: bool) {
        let Some(abs) = self.abs() else { return };
        let rel = self.path.clone().unwrap_or_default();
        self.generation += 1;
        self.reloading = reload && self.ready;
        let generation = self.generation;
        let (tx, rx) = channel();
        self.loading = Some(rx);
        std::thread::spawn(move || {
            let (stamp, hash, body) = load_file(&abs, &rel);
            let _ = tx.send(Load { generation, stamp, hash, body });
            SignalToUI::set_ui_signal();
        });
        self.view.redraw(cx);
    }

    fn poll_load(&mut self, cx: &mut Cx) {
        let Some(rx) = self.loading.as_ref() else { return };
        let Ok(load) = rx.try_recv() else { return };
        self.loading = None;
        if load.generation != self.generation {
            return;
        }
        self.seen_stamp = load.stamp;
        match load.body {
            LoadBody::Notice(note) => {
                self.ready = false;
                self.disk_hash = load.hash;
                self.view.label(cx, ids!(notice_text)).set_text(cx, &note);
                self.view.view(cx, ids!(notice)).set_visible(cx, true);
                self.view.view(cx, ids!(code_box)).set_visible(cx, false);
                if load.stamp.is_none() {
                    self.set_conflict(cx, DiskConflict::Deleted);
                }
            }
            LoadBody::Text { prepared, view, format } => {
                // Typed into while the reload was read: the edits win, the bar asks.
                if self.reloading && self.dirty {
                    self.set_conflict(cx, DiskConflict::Changed);
                    return;
                }
                let document = CodeDocument::from_prepared(prepared);
                let digest = document.digest();
                let version = document.version();
                let session = match CodeSession::from_prepared(document.clone(), view) {
                    Ok(session) => session,
                    Err(_) => CodeSession::new(document.clone()),
                };
                let code = self.code(cx);
                if let Some(mut code_view) = code.borrow_mut::<CodeView>() {
                    let old_caret = code_view.session.as_ref().map(|s| {
                        let sel = s.selections()[s.last_added_selection_index().unwrap_or(0)];
                        sel.cursor.position
                    });
                    if let (true, Some(caret)) = (self.reloading, old_caret) {
                        let caret = session.clamp_position(caret);
                        session.set_selection(caret, Affinity::Before, SelectionMode::Simple, NewGroup::Yes);
                    }
                    code_view.set_session(cx, session);
                    code_view.editor.line_washes.clear();
                }
                self.view.view(cx, ids!(notice)).set_visible(cx, false);
                self.format = format;
                self.disk_hash = load.hash;
                self.saved_digest = Some(digest);
                self.checked_version = version;
                self.ready = true;
                if !self.is_markdown() {
                    self.final_view = false;
                }
                self.view.view(cx, ids!(code_box)).set_visible(cx, !self.final_view);
                self.view.view(cx, ids!(final_box)).set_visible(cx, self.final_view);
                if self.final_view {
                    // The reloaded text replaces the document: the final view
                    // follows it, its caret where it was.
                    let md = self.md(cx);
                    if let Some(mut md) = md.borrow_mut::<MarkdownEditor>() {
                        let caret = md.caret();
                        let view_y = md.caret_view_y();
                        md.attach(cx, document.clone());
                        md.set_caret(cx, caret, view_y);
                    }
                    self.final_generation = self.generation;
                }
                self.show_mode(cx);
                self.set_conflict(cx, DiskConflict::None);
                self.set_dirty(cx, false);
                if let Some((line, col)) = self.pending_goto.take() {
                    self.goto(cx, line, col);
                }
                self.marked.clear();
                self.mark_diagnostics(cx, true);
                let washes = std::mem::take(&mut self.pending_washes);
                if !washes.is_empty() {
                    self.light(cx, washes);
                }
                self.emit_caret(cx);
            }
        }
        self.reloading = false;
        self.view.redraw(cx);
    }

    /// Mark the errors the run manager has for this file (the newest build of
    /// each app, the code of each `makepad run` as last saved): each place
    /// underlined, its message written after its line. `force`: the document
    /// is new (a load), mark even when the errors did not change.
    fn mark_diagnostics(&mut self, cx: &mut Cx, force: bool) {
        static HOOKED: std::sync::Once = std::sync::Once::new();
        HOOKED.call_once(|| RunManager::global().on_change(std::sync::Arc::new(|| SignalToUI::set_ui_signal())));
        let m = RunManager::global();
        let generation = m.generation();
        if !self.ready || (!force && generation == self.marks_seen) {
            return;
        }
        self.marks_seen = generation;
        let Some(path) = self.path.clone() else { return };
        let diags = m.diagnostics_for(&path);
        if !force && diags == self.marked {
            return;
        }
        let code = self.code(cx);
        let Some(mut code_view) = code.borrow_mut::<CodeView>() else { return };
        let Some(session) = code_view.session.as_ref() else { return };
        let lines: Vec<String> = session.document().as_text().as_lines().to_vec();
        let (decorations, inlays) = diagnostic_marks(&lines, &diags);
        let mut document = session.document().clone();
        if document.replace_prepared_decorations(decorations).is_err() {
            return;
        }
        document.set_inline_inlays(inlays);
        session.relayout_inline();
        code_view.redraw(cx);
        self.marked = diags;
    }

    /// Wash these lines, fading; bring the first into view if it is off.
    fn light(&mut self, cx: &mut Cx, lines: Vec<std::ops::Range<usize>>) {
        let now = Instant::now();
        let first = lines.iter().map(|r| r.start).min();
        self.washes = lines.into_iter().map(|r| (r, now)).collect();
        if let Some(mut code_view) = self.code(cx).borrow_mut::<CodeView>() {
            if let Some(first) = first {
                let visible = code_view.editor.visible_lines();
                if !visible.contains(&first) || first + 1 >= visible.end {
                    code_view.editor.center_line(cx, first);
                }
            }
        }
        self.step_washes(cx);
    }

    fn step_washes(&mut self, cx: &mut Cx) {
        let now = Instant::now();
        self.washes.retain(|(_, at)| now.duration_since(*at).as_secs_f64() < WASH_HOLD + WASH_SECONDS);
        let washes: Vec<_> = self
            .washes
            .iter()
            .map(|(range, at)| {
                let t = (now.duration_since(*at).as_secs_f64() - WASH_HOLD).max(0.0) / WASH_SECONDS;
                let fade = 1.0 - t.min(1.0);
                (range.clone(), (fade * fade) as f32)
            })
            .collect();
        if let Some(mut code_view) = self.code(cx).borrow_mut::<CodeView>() {
            code_view.editor.line_washes = washes;
            code_view.redraw(cx);
        }
        if !self.washes.is_empty() {
            self.wash_frame = cx.new_next_frame();
        }
    }

    fn set_dirty(&mut self, cx: &mut Cx, dirty: bool) {
        if self.dirty != dirty {
            self.dirty = dirty;
            cx.widget_action(self.widget_uid(), FileEditorAction::Dirty(dirty));
        }
    }

    /// Recompute dirty when the document moved: it differs from what was
    /// last loaded or saved (an undo back to it is clean again).
    fn update_dirty(&mut self, cx: &mut Cx) {
        let code = self.code(cx);
        let Some(view) = code.borrow::<CodeView>() else { return };
        let Some(session) = view.session.as_ref() else { return };
        let version = session.document().version();
        if version == self.checked_version {
            return;
        }
        self.checked_version = version;
        let dirty = Some(session.document().digest()) != self.saved_digest;
        drop(view);
        self.set_dirty(cx, dirty);
    }

    fn emit_caret(&mut self, cx: &mut Cx) {
        let code = self.code(cx);
        let Some(view) = code.borrow::<CodeView>() else { return };
        let Some(session) = view.session.as_ref() else { return };
        let mut position = session.selections()[session.last_added_selection_index().unwrap_or(0)].cursor.position;
        if self.final_view {
            if let Some(md) = self.md(cx).borrow::<MarkdownEditor>() {
                position = md.caret();
            }
        }
        let col = session
            .document()
            .as_text()
            .as_lines()
            .get(position.line_index)
            .map(|line| line.get(..position.byte_index).map(|s| s.chars().count()).unwrap_or(0))
            .unwrap_or(0);
        let caret = (position.line_index as u32 + 1, col as u32 + 1);
        drop(view);
        if caret != self.caret {
            self.caret = caret;
            cx.widget_action(self.widget_uid(), FileEditorAction::Caret { line: caret.0, col: caret.1 });
        }
    }

    fn set_conflict(&mut self, cx: &mut Cx, conflict: DiskConflict) {
        if self.conflict == conflict {
            return;
        }
        self.conflict = conflict;
        let name = self.path.as_deref().map(|p| p.rsplit('/').next().unwrap_or(p)).unwrap_or("");
        let (text, keys) = match conflict {
            DiskConflict::None => (String::new(), ""),
            DiskConflict::Changed => (format!("{name} changed on disk"), "click, then r / k"),
            DiskConflict::Deleted => (format!("{name} deleted on disk"), "save writes it back"),
        };
        self.view.label(cx, ids!(disk_text)).set_text(cx, &text);
        self.view.label(cx, ids!(disk_keys)).set_text(cx, keys);
        self.view.button(cx, ids!(reload)).set_visible(cx, conflict == DiskConflict::Changed);
        self.view.view(cx, ids!(disk_bar)).set_visible(cx, conflict != DiskConflict::None);
        self.view.redraw(cx);
    }

    fn reload_from_disk(&mut self, cx: &mut Cx) {
        self.set_conflict(cx, DiskConflict::None);
        // The edits are dropped: the reload is not blocked by them.
        self.dirty = false;
        cx.widget_action(self.widget_uid(), FileEditorAction::Dirty(false));
        self.start_load(cx, true);
        self.focus(cx);
    }

    fn keep_mine(&mut self, cx: &mut Cx) {
        if self.conflict == DiskConflict::Deleted {
            // Nothing on disk matches the buffer any more.
            self.saved_digest = None;
            self.set_dirty(cx, true);
        }
        self.pending_washes.clear();
        self.set_conflict(cx, DiskConflict::None);
        self.focus(cx);
    }

    fn handle_bar(&mut self, cx: &mut Cx, event: &Event, actions: &Actions) {
        if self.conflict == DiskConflict::None {
            return;
        }
        if self.view.button(cx, ids!(reload)).clicked(actions) && self.conflict == DiskConflict::Changed {
            self.reload_from_disk(cx);
            return;
        }
        if self.view.button(cx, ids!(keep)).clicked(actions) {
            self.keep_mine(cx);
            return;
        }
        let area = self.view.view(cx, ids!(disk_bar)).area();
        match event.hits(cx, area) {
            Hit::FingerDown(_) => cx.set_key_focus(area),
            Hit::KeyDown(KeyEvent { key_code: KeyCode::KeyR, .. }) if self.conflict == DiskConflict::Changed => {
                self.reload_from_disk(cx)
            }
            Hit::KeyDown(KeyEvent { key_code: KeyCode::KeyK, .. }) => self.keep_mine(cx),
            _ => {}
        }
    }
}

impl FileEditor {
    /// Files dropped on the editor: their paths are typed at the caret (a
    /// path with spaces in double quotes), as the terminal does.
    fn drop_paths(&mut self, cx: &mut Cx, scope: &mut Scope, drop: &DropEvent) {
        // The final view takes its own drops (pictures, with a ghost).
        if !self.ready || self.final_view || *drop.handled.lock().unwrap_or_else(|e| e.into_inner()) {
            return;
        }
        let code = self.code(cx);
        if !code.area().clipped_rect(cx).contains(drop.abs) {
            return;
        }
        let text = drop_text(&drop.items);
        if text.is_empty() {
            return;
        }
        *drop.handled.lock().unwrap_or_else(|e| e.into_inner()) = true;
        if let Some(mut code_view) = code.borrow_mut::<CodeView>() {
            code_view.editor.set_key_focus(cx);
        }
        let mut input = TextInputEvent::default();
        input.input = text;
        input.was_paste = true;
        self.view.handle_event(cx, &Event::TextInput(input), scope);
    }
}

/// The paths a drop carries, one per line's worth of text: separated by
/// spaces, a path with a space quoted.
fn drop_text(items: &[DragItem]) -> String {
    items
        .iter()
        .filter_map(|item| match item {
            DragItem::FilePath { path, internal_id: None } => {
                Some(if path.contains(' ') { format!("\"{path}\"") } else { path.clone() })
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Code wrote a file (a picture brought into a document, an exported PDF):
/// the file tree lists the folder again, as it watches nothing itself.
fn refresh_files(cx: &mut Cx) {
    if let Some(ws) = Workspace::of(cx) {
        ws.index.refresh();
    }
}

impl Widget for FileEditor {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        match event {
            Event::Signal => {
                self.poll_load(cx);
                self.mark_diagnostics(cx, false);
            }
            Event::WindowLostFocus(_) => self.window_active = false,
            Event::WindowGotFocus(_) => {
                self.window_active = true;
                self.check_disk(cx);
            }
            _ => {}
        }
        if let Event::Drop(drop) = event {
            self.drop_paths(cx, scope, drop);
        }
        if self.poll.is_event(event).is_some() && self.window_active {
            self.check_disk(cx);
        }
        if self.wash_frame.is_event(event).is_some() {
            self.step_washes(cx);
        }
        self.handle_print(cx, event);
        let mut actions = cx.capture_actions(|cx| self.view.handle_event(cx, event, scope));
        super::forward_tips(cx, &actions);
        self.handle_bar(cx, event, &actions);
        if !self.ready {
            return;
        }
        // The format keys edit the final view, whose actions follow.
        let format_actions = cx.capture_actions(|cx| self.handle_format(cx, &actions));
        actions.extend(format_actions);
        let code = self.code(cx);
        let uid = code.widget_uid();
        let mut changed = false;
        let mut toggle = false;
        // Print (true: to the print sheet where there is one) or export.
        let mut print = None;
        for action in actions.filter_widget_actions(uid) {
            match action.cast::<CodeViewAction>() {
                CodeViewAction::Changed => changed = true,
                CodeViewAction::UnhandledKey(KeyEvent { key_code: KeyCode::KeyS, modifiers, .. })
                    if modifiers.is_primary() && !modifiers.shift && !modifiers.alt =>
                {
                    let _ = self.save(cx);
                }
                CodeViewAction::UnhandledKey(KeyEvent { key_code: KeyCode::Slash, modifiers, .. })
                    if modifiers.is_primary() && !modifiers.shift && !modifiers.alt =>
                {
                    toggle = true;
                }
                CodeViewAction::UnhandledKey(KeyEvent { key_code: KeyCode::KeyP, modifiers, .. })
                    if modifiers.is_primary() && modifiers.shift && !modifiers.alt =>
                {
                    print = Some(true);
                }
                _ => {}
            }
        }
        let md_uid = self.md(cx).widget_uid();
        let mut md_changed = false;
        let mut light = false;
        for action in actions.filter_widget_actions(md_uid) {
            match action.cast::<MarkdownEditorAction>() {
                MarkdownEditorAction::Caret => {
                    self.emit_caret(cx);
                    light = true;
                }
                MarkdownEditorAction::Changed => {
                    md_changed = true;
                    light = true;
                }
                MarkdownEditorAction::EditLink(url) => self.open_link_bar(cx, url),
                MarkdownEditorAction::EditPicture { alt, src } => self.open_picture_bar(cx, &alt, &src),
                MarkdownEditorAction::OpenLink(url) => self.follow_link(cx, &url),
                MarkdownEditorAction::Problem(problem) => self.print_note(cx, &problem),
                MarkdownEditorAction::WroteFile(_) => refresh_files(cx),
                MarkdownEditorAction::UnhandledKey(KeyEvent { key_code: KeyCode::KeyS, modifiers, .. })
                    if modifiers.is_primary() && !modifiers.shift && !modifiers.alt =>
                {
                    let _ = self.save(cx);
                }
                MarkdownEditorAction::UnhandledKey(KeyEvent { key_code: KeyCode::Slash, modifiers, .. })
                    if modifiers.is_primary() && !modifiers.shift && !modifiers.alt =>
                {
                    toggle = true;
                }
                MarkdownEditorAction::UnhandledKey(KeyEvent { key_code: KeyCode::KeyP, modifiers, .. })
                    if modifiers.is_primary() && modifiers.shift && !modifiers.alt =>
                {
                    print = Some(true);
                }
                MarkdownEditorAction::UnhandledKey(KeyEvent { key_code: KeyCode::KeyF, modifiers, .. })
                    if modifiers.is_primary() && !modifiers.shift && !modifiers.alt =>
                {
                    self.open_final_find(cx);
                }
                _ => {}
            }
        }
        if md_changed && self.view.view(cx, ids!(final_find)).visible() {
            self.show_find_count(cx);
        }
        if self.view.button(cx, ids!(print_key)).clicked(&actions) {
            print = Some(true);
        } else if self.view.button(cx, ids!(pdf_key)).clicked(&actions) {
            print = Some(false);
        }
        if let Some(printer) = print {
            self.start_print(cx, printer);
        }
        if self.view.button(cx, ids!(source_mode)).clicked(&actions) {
            self.set_final_view(cx, false);
        } else if self.view.button(cx, ids!(final_mode)).clicked(&actions) {
            self.set_final_view(cx, true);
        } else if toggle {
            let on = !self.final_view;
            self.set_final_view(cx, on);
        }
        if md_changed {
            // The hidden source view takes the final view's edits now, so its
            // selections and layout stay current for the bar, the washes and
            // the next switch.
            if let Some(mut view) = code.borrow_mut::<CodeView>() {
                if let Some(session) = view.session.as_mut() {
                    session.handle_changes();
                }
            }
            self.update_dirty(cx);
        }
        if light {
            self.light_format_keys(cx);
        }
        if changed {
            self.update_dirty(cx);
            // The final view keeps up with the source while it is hidden.
            if self.final_generation == self.generation {
                if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
                    md.follow_edits(cx);
                }
            }
        }
        if event.requires_visibility() || changed || matches!(event, Event::KeyDown(_) | Event::Signal) {
            self.emit_caret(cx);
        }
        let focus = cx.has_key_focus(code.area());
        if focus && !self.had_focus {
            self.check_disk(cx);
        }
        self.had_focus = focus;
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let step = self.view.draw_walk(cx, scope, walk);
        // A print job runs in either view, the final one hidden or not.
        if let Some(mut md) = self.md(cx).borrow_mut::<MarkdownEditor>() {
            md.draw_print(cx);
        }
        // After an edit the caret's row parses again in the draw: the keys
        // follow it from there.
        self.light_format_keys(cx);
        for (pending, field) in [
            (std::mem::take(&mut self.link_focus_pending), ids!(link_url)),
            (std::mem::take(&mut self.picture_focus_pending), ids!(picture_alt)),
            (std::mem::take(&mut self.find_focus_pending), ids!(find_query)),
        ] {
            if pending {
                let input = self.view.text_input(cx, field);
                input.set_key_focus(cx);
                if let Some(mut field) = input.borrow_mut() {
                    field.select_all(cx);
                };
            }
        }
        if self.focus_pending && self.ready {
            self.focus_pending = false;
            if self.final_view {
                if let Some(md) = self.md(cx).borrow::<MarkdownEditor>() {
                    md.set_key_focus(cx);
                }
            } else if let Some(mut code_view) = self.code(cx).borrow_mut::<CodeView>() {
                code_view.editor.set_key_focus(cx);
            }
        }
        step
    }
}

/// The editor marks of `diags` in a text of `lines`: an underline from each
/// place over the identifier there (one character otherwise; the whole line
/// when the column is past its end), sorted and never overlapping, and one
/// text after each line naming its errors ("✗ message", warnings "⚠").
/// Places outside the text are left out.
pub fn diagnostic_marks(lines: &[String], diags: &[Diagnostic]) -> (Vec<Decoration>, Vec<(usize, usize, InlineInlay)>) {
    let mut spans: Vec<(Position, Position, DecorationType)> = Vec::new();
    let mut notes: Vec<(usize, String)> = Vec::new();
    for d in diags {
        let Some(index) = (d.line as usize).checked_sub(1) else { continue };
        let Some(text) = lines.get(index) else { continue };
        let ty = if d.level == Level::Error { DecorationType::Error } else { DecorationType::Warning };
        let col = (d.col as usize).saturating_sub(1);
        let (start, end) = match text.char_indices().nth(col) {
            Some((start, c)) => {
                let word = |c: char| c.is_alphanumeric() || c == '_';
                let end = if word(c) {
                    text[start..].char_indices().find(|&(_, c)| !word(c)).map_or(text.len(), |(i, _)| start + i)
                } else {
                    start + c.len_utf8()
                };
                (start, end)
            }
            None => (text.len() - text.trim_start().len(), text.len()),
        };
        if end > start {
            spans.push((Position { line_index: index, byte_index: start }, Position { line_index: index, byte_index: end }, ty));
        }
        let mark = if d.level == Level::Error { "✗" } else { "⚠" };
        match notes.iter_mut().find(|(line, _)| *line == index) {
            Some((_, note)) => note.push_str(&format!("  ·  {mark} {}", d.message)),
            None => notes.push((index, format!("    {mark} {}", d.message))),
        }
    }
    spans.sort_by_key(|(start, _, _)| *start);
    let mut decorations: Vec<Decoration> = Vec::new();
    for (start, end, ty) in spans {
        if decorations.last().is_some_and(|last| last.end() > start) {
            continue;
        }
        decorations.push(Decoration::new(decorations.len(), start, end, ty));
    }
    let inlays = notes.into_iter().map(|(line, note)| (line, lines[line].len(), InlineInlay::Text(note))).collect();
    (decorations, inlays)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run's error marks its place in the editor: the identifier at the
    /// column underlined, the message after the line; a column past the end
    /// underlines the line; places outside the file are left out.
    #[test]
    fn a_run_error_is_marked_at_its_line() {
        let lines: Vec<String> = ["fn main() {", "    let bad: u32 = \"a\";", "}"].iter().map(|l| l.to_string()).collect();
        let at = |line, col, level, message: &str| Diagnostic { level, message: message.into(), path: Some("src/main.rs".into()), line, col };
        let diags = [
            at(2, 20, Level::Error, "E0308: mismatched types"),
            at(2, 9, Level::Warning, "unused variable"),
            at(3, 9, Level::Error, "past the end"),
            at(9, 1, Level::Error, "outside"),
        ];
        let (decorations, inlays) = diagnostic_marks(&lines, &diags);
        let spans: Vec<_> = decorations.iter().map(|d| (d.start().line_index, d.start().byte_index, d.end().byte_index, d.ty)).collect();
        assert_eq!(spans, [(1, 8, 11, DecorationType::Warning), (1, 19, 20, DecorationType::Error), (2, 0, 1, DecorationType::Error)]);
        assert_eq!(inlays.len(), 2);
        assert_eq!(inlays[0], (1, lines[1].len(), InlineInlay::Text("    ✗ E0308: mismatched types  ·  ⚠ unused variable".into())));
        assert_eq!(inlays[1].0, 2);
    }

    #[test]
    fn crlf_and_bom_round_trip() {
        let disk = b"\xEF\xBB\xBFa\r\nb\r\n";
        let (text, format) = decode_text(disk).unwrap();
        assert_eq!(text, "a\nb\n");
        assert_eq!(format, TextFormat { crlf: true, bom: true });
        assert_eq!(encode_text(&text, format), disk.to_vec());
    }

    #[test]
    fn lf_without_trailing_newline_stays() {
        let (text, format) = decode_text(b"x\ny").unwrap();
        assert_eq!(text, "x\ny");
        assert_eq!(format, TextFormat::default());
        assert_eq!(encode_text(&text, format), b"x\ny".to_vec());
    }

    #[test]
    fn dropped_paths_are_typed_as_text_and_spaces_are_quoted() {
        let items = vec![
            DragItem::FilePath { path: "/h/Screenshots/a.png".into(), internal_id: None },
            DragItem::FilePath { path: "/h/my shots/b.png".into(), internal_id: None },
            DragItem::String { value: "x".into(), internal_id: None },
            DragItem::FilePath { path: "/own".into(), internal_id: Some(LiveId(1)) },
        ];
        assert_eq!(drop_text(&items), "/h/Screenshots/a.png \"/h/my shots/b.png\"");
        assert_eq!(drop_text(&[]), "");
    }

    #[test]
    fn extension_of_a_path() {
        assert_eq!(extension("src/a.rs"), Some("rs"));
        assert_eq!(extension("a.d/Makefile"), None);
        assert_eq!(extension(".gitignore"), None);
        assert_eq!(extension("x/.env.local"), Some("local"));
    }

    #[test]
    fn binary_and_non_utf8_are_notices() {
        assert!(decode_text(b"ab\0cd").is_err());
        assert!(decode_text(&[0x66, 0xff, 0xfe]).is_err());
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("code-editor-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.txt");
        std::fs::write(&file, "old").unwrap();
        write_atomic(&file, b"new").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1);
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    /// The picture broke once (a doc's `../images/x.png` showed nothing): a Markdown file opened
    /// in the workspace states the workspace as its picture root.
    #[test]
    fn a_markdown_file_shows_pictures_from_the_whole_workspace() {
        let root = if cfg!(windows) { PathBuf::from(r"C:\ws") } else { PathBuf::from("/ws") };
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut editor = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::ui::script_mod(vm);
            script_mod(vm);
            let v = script_eval!(vm, {use mod.widgets.* FileEditor{}});
            FileEditor::script_from_value(vm, v)
        });
        editor.open(&mut cx, &root, "docs/guide.md");
        let md = editor.md(&mut cx);
        let md = md.borrow::<MarkdownEditor>().expect("the final view exists");
        let dirs = md.picture_dirs().expect("a file in the workspace has picture folders");
        assert_eq!(dirs.base(), root.join("docs"), "relative pictures join the document's folder");
        assert_eq!(dirs.root(), root, "the workspace root bounds the pictures");
    }
}
