//! The Bookkeeping & VAT window's content: the bookkeeping workbook as a
//! live spreadsheet, a toolbar that brings bank statements and invoice
//! sheets in, the audit readiness of the period on screen, and a sidebar
//! with the assistant and a preview of the email or the PDF of a row.
//!
//! The view owns no thread. Files, mail and PDFs are read by the
//! bookkeeping I/O worker and the model answers through the turn
//! controller; both wake the UI, and `poll` takes what arrived without
//! waiting. Per wake that is the replies in hand and, for a reply that
//! changes the books, one pass over the bank rows for the pill.
//!
//! The one place that waits is the end: `shutdown` and `clear_mail_client`
//! join the worker, so the workbook on disk is the last one.

use crate::{
    ai_scanner::workbook_bridge::SendWorkbook,
    attachment_cache::AttachmentCache,
    bookkeeping::{
        agent::{BookkeepingAgentBackend, BookkeepingTurnController, BookkeepingTurnEvent, HubBookkeepingAgent, TurnOutcome},
        bank_import::StatementParseReport,
        io_worker::{BookkeepingIoWorker, EmailPreviewData, HubStatementModel, IoDeps, IoReply, IoRequest, LoadedWorkbook, StatementError, SubmitError},
        matcher::apply_deterministic_match_pass,
        workbook::{
            bank_col, compute_audit_readiness, existing_tx_ids, fiscal_year, import_bank_transactions, import_virtual_mailbox_workbook, invoice_col, new_bookkeeping_workbook, resolve_row_link,
            save_bookkeeping_workbook, set_fiscal_year, SHEET_BANK, SHEET_EXPENSES, SHEET_SALES,
        },
        BookkeepingAction, BookkeepingLink, InvoiceKind, QuarterPeriod,
    },
    gmail::client::GmailClient,
    mailbox_view::{open_attachment, open_folder},
    pdf_preview_ui::{PdfLoadEvent, PdfPreview},
};
use makepad_ai_hub::local_llm::WakeHook;
use makepad_app_sheets::{
    sheet::Workbook,
    view::{MpSheetsAction, MpSheetsRef, MpSheetsWidgetRefExt},
};
use makepad_widgets::makepad_platform::file_dialogs::{FileDialog, FileDialogAction};
use makepad_widgets::*;
use std::{
    collections::VecDeque,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Edits are written this long after the last one.
pub const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
/// The sidebar's width where the window has the room.
const SIDEBAR_W: f64 = 400.0;
const DIALOG_OPEN: LiveId = live_id!(bk_open_workbook);
const DIALOG_STATEMENT: LiveId = live_id!(bk_import_statement);
const DIALOG_INVOICES: LiveId = live_id!(bk_link_invoices);
/// The attachment buttons of the email preview.
const ATTACHMENT_ROWS: usize = 8;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*
    mod.widgets.BookkeepingViewBase = #(BookkeepingView::register_widget(vm))
    // The mailbox window's palette, from the theme's roles alone: light and
    // dark both follow the system appearance.
    let secondary = #(crate::view::secondary_text_color(vm))
    let clear = theme.color_d_hidden
    let panel_bg = mix(theme.color_bg_app, theme.color_text, 0.035)
    let selection = mix(theme.color_bg_app, theme.color_focus, 0.26)
    let field_bg = mix(theme.color_bg_app, theme.color_text, 0.07)
    let hairline = mix(theme.color_bg_app, theme.color_text, 0.10)
    let error_text = mix(theme.color_error, theme.color_text, 0.35)
    let Text = Label{width: Fill height: Fit padding: 0 draw_text +: {color: theme.color_text wrap: Words text_style: theme.font_regular{font_size: 10.5}}}
    let Muted = Text{draw_text +: {color: secondary}}
    let Strong = Text{draw_text +: {text_style: theme.font_bold{font_size: 10.5}}}
    let FieldName = Muted{draw_text.text_style: theme.font_bold{font_size: 9}}
    let Rule = SolidView{width: Fill height: 1 draw_bg.color: hairline}
    let VRule = SolidView{width: 1 height: Fill draw_bg.color: hairline}
    let Sep = View{width: 9 height: 26 align: Align{x: 0.5 y: 0.5} VRule{height: 16}}
    let QuietButton = ButtonFlat{
        margin: 0 padding: Inset{left: 7 right: 7 top: 3 bottom: 3} height: 26 spacing: 5
        draw_text +: {color: secondary color_hover: theme.color_text color_focus: theme.color_text text_style: theme.font_regular{font_size: 9.5}}
        draw_icon +: {color: secondary color_hover: theme.color_text}
        icon_walk: Walk{width: 14 height: 14}
        draw_bg +: {border_size: 0 border_radius: 5 color: clear color_hover: field_bg color_down: selection color_focus: clear}
    }
    let Chip = QuietButton{height: 26 padding: Inset{left: 10 right: 10 top: 2 bottom: 2} draw_bg +: {color: field_bg color_hover: hairline color_focus: field_bg border_radius: 13}}
    // The one action a row of chips is for.
    let Primary = Chip{draw_text +: {color: theme.color_text color_hover: theme.color_text text_style: theme.font_bold{font_size: 9.5}} draw_bg +: {color: selection color_hover: mix(theme.color_bg_app, theme.color_focus, 0.38) color_down: mix(theme.color_bg_app, theme.color_focus, 0.5) color_focus: selection}}
    // One choice among a few: the one taken stands on the selection tint.
    let Choice = View{width: Fit height: 26 flow: Right
        pick := Chip{}
        picked := Chip{visible: false draw_text +: {color: theme.color_text} draw_bg +: {color: selection color_hover: selection color_down: selection color_focus: selection}}
    }
    let BkScrollBar = ScrollBar{bar_size: 8 bar_side_margin: 2 draw_bg +: {size: 4 border_size: 0 border_radius: 2 color: mix(theme.color_bg_app, theme.color_text, 0.22) color_hover: secondary color_drag: secondary}}
    let Field = TextInput{width: Fill height: 30 is_multiline: false}
    let AttachmentRow = QuietButton{
        visible: false width: Fill height: 26 align: Align{x: 0.0 y: 0.5}
        draw_text +: {color: theme.color_text}
        draw_icon.svg: crate_resource("self:resources/icons/outline_attachment.svg")
    }
    // The transcript: what the person asked, what Qwen answered, the tools
    // of a round behind one line, and a note of the window's own.
    let ChatUser = View{width: Fill height: Fit flow: Down padding: Inset{left: 44 right: 12 top: 6 bottom: 2}
        RoundedView{width: Fill height: Fit padding: Inset{left: 10 right: 10 top: 7 bottom: 7} draw_bg +: {color: selection border_radius: 8}
            text := Text{}
        }
    }
    let ChatAssistant = View{width: Fill height: Fit flow: Down spacing: 2 padding: Inset{left: 14 right: 14 top: 6 bottom: 2}
        Muted{height: Fit text: "Qwen" draw_text.text_style: theme.font_bold{font_size: 8.5}}
        text := Text{}
    }
    let ChatTools = View{width: Fill height: Fit flow: Down padding: Inset{left: 7 right: 12 top: 1 bottom: 1}
        toggle := QuietButton{width: Fill height: 24 align: Align{x: 0.0 y: 0.5}}
        detail := Muted{visible: false height: Fit padding: Inset{left: 20 bottom: 4} draw_text.text_style: theme.font_regular{font_size: 9.5}}
    }
    let ChatNote = View{width: Fill height: Fit padding: Inset{left: 14 right: 14 top: 4 bottom: 2}
        text := Muted{draw_text.text_style: theme.font_regular{font_size: 9.5}}
    }
    let LinkFile = View{width: Fill height: 28 padding: Inset{left: 14 right: 14}
        pick := QuietButton{width: Fill height: 28 align: Align{x: 0.0 y: 0.5} draw_text +: {color: theme.color_text} draw_icon.svg: crate_resource("self:resources/icons/projects.svg")}
    }
    mod.widgets.BookkeepingView = set_type_default() do mod.widgets.BookkeepingViewBase{
        width: Fill height: Fill flow: Overlay show_bg: true draw_bg.color: theme.color_bg_app
        main := View{width: Fill height: Fill flow: Down
            // The tools wrap when the window narrows; the pill and the pane's
            // switch keep the right edge.
            toolbar := View{width: Fill height: Fit flow: Right spacing: 8 align: Align{y: 0.5} padding: Inset{left: 10 right: 10 top: 9 bottom: 9}
                tools := View{width: Fill height: Fit flow: Flow.Right{wrap: true} spacing: 4 align: Align{y: 0.5}
                    bk_new := Chip{text: "New"}
                    bk_open := Chip{text: "Open .xlsx"}
                    bk_import := Chip{text: "Import Statement"}
                    bk_link := Chip{text: "Link Invoice Sheets"}
                    Sep{}
                    bk_year := DropDown{width: 78 height: 26 margin: 0 labels: ["Year"]}
                    bk_q1 := Choice{pick +: {text: "Q1"} picked +: {text: "Q1"}}
                    bk_q2 := Choice{pick +: {text: "Q2"} picked +: {text: "Q2"}}
                    bk_q3 := Choice{pick +: {text: "Q3"} picked +: {text: "Q3"}}
                    bk_q4 := Choice{pick +: {text: "Q4"} picked +: {text: "Q4"}}
                    bk_whole_year := Choice{pick +: {text: "Year"} picked +: {text: "Year"}}
                    Sep{}
                    bk_auto_match := Primary{text: "Auto-Match"}
                    bk_save := Chip{text: "Save"}
                    bk_reveal := Chip{text: "Reveal"}
                }
                pill := RoundedView{width: Fit height: 26 flow: Right spacing: 7 align: Align{y: 0.5} padding: Inset{left: 11 right: 12} draw_bg +: {color: field_bg border_radius: 13}
                    View{width: 7 height: 7 flow: Overlay
                        pill_open := RoundedView{width: 7 height: 7 draw_bg +: {color: theme.color_warning border_radius: 3.5}}
                        pill_ready := RoundedView{visible: false width: 7 height: 7 draw_bg +: {color: theme.color_success border_radius: 3.5}}
                    }
                    audit_pill := Text{width: Fit height: Fit max_lines: 1 text: "Matched 0/0" draw_text.text_style: theme.font_regular{font_size: 9.5}}
                }
                bk_ai_pane := Chip{text: "AI Pane ▸"}
            }
            Rule{}
            body := View{width: Fill height: Fill flow: Right
                sheet_column := View{width: Fill height: Fill flow: Down
                    sheets := MpSheets{}
                    Rule{}
                    // What the books are doing, in one line that is always
                    // there: nothing moves when it changes.
                    status_bar := View{width: Fill height: 30 flow: Right spacing: 10 align: Align{y: 0.5} padding: Inset{left: 14 right: 8}
                        file := Muted{width: Fit height: Fit max_lines: 1 draw_text.text_style: theme.font_regular{font_size: 9}}
                        status := Muted{height: Fit max_lines: 1 text_overflow: Ellipsis draw_text.text_style: theme.font_regular{font_size: 9}}
                        status_error := Text{visible: false height: Fit max_lines: 1 text_overflow: Ellipsis draw_text +: {color: error_text text_style: theme.font_regular{font_size: 9}}}
                        working := View{visible: false width: Fit height: Fill flow: Right spacing: 6 align: Align{y: 0.5}
                            working_text := Strong{width: Fit height: Fit max_lines: 1 text: "Qwen working…" draw_text.text_style: theme.font_bold{font_size: 9}}
                            working_stop := Chip{height: 22 text: "Stop"}
                        }
                    }
                }
                side_rule := VRule{}
                sidebar := View{width: 400 height: Fill flow: Down show_bg: true draw_bg.color: panel_bg
                    View{width: Fill height: 40 flow: Right spacing: 4 align: Align{y: 0.5} padding: Inset{left: 10 right: 8}
                        tab_ai := Choice{pick +: {text: "AI Assistant"} picked +: {text: "AI Assistant"}}
                        tab_preview := Choice{pick +: {text: "Preview"} picked +: {text: "Preview"}}
                    }
                    Rule{}
                    ai_pane := View{width: Fill height: Fill flow: Down
                        chat_empty := View{width: Fill height: Fill flow: Down spacing: 6 padding: Inset{left: 16 right: 16 top: 16}
                            Strong{text: "Ask Qwen about the books"}
                            Muted{text: "A local Qwen 3.8 reads the bank rows, searches your mail for the invoice of a payment, reads the PDF and links it. What it writes is one undo step each."}
                        }
                        chat_box := View{visible: false width: Fill height: Fill
                            chat := PortalList{scroll_bar: BkScrollBar{} width: Fill height: Fill
                                User := ChatUser{}
                                Assistant := ChatAssistant{}
                                Tools := ChatTools{}
                                Note := ChatNote{}
                            }
                        }
                        compact_row := View{visible: false width: Fill height: Fit flow: Right spacing: 8 align: Align{y: 0.5} padding: Inset{left: 14 right: 10 top: 6 bottom: 6}
                            Muted{height: Fit text: "The conversation no longer fits Qwen's memory." draw_text.text_style: theme.font_regular{font_size: 9.5}}
                            bk_compact := Chip{text: "Compact & Continue"}
                        }
                        Rule{}
                        View{width: Fill height: Fit flow: Flow.Right{wrap: true} spacing: 4 padding: Inset{left: 10 right: 10 top: 8 bottom: 6}
                            chip_find_missing := Chip{text: "Find Missing"}
                            chip_review_diffs := Chip{text: "Review Diffs"}
                            chip_check_vat := Chip{text: "Check VAT"}
                            chip_undo_ai := Chip{text: "Undo AI"}
                        }
                        View{width: Fill height: Fit padding: Inset{left: 10 right: 10}
                            chat_input := Field{empty_text: "Ask Qwen to match/check..."}
                        }
                        View{width: Fill height: 42 flow: Right spacing: 6 align: Align{y: 0.5} padding: Inset{left: 14 right: 10}
                            route := Muted{height: Fit max_lines: 1 text_overflow: Ellipsis draw_text.text_style: theme.font_regular{font_size: 8.5}}
                            bk_new_chat := QuietButton{text: "New Chat"}
                            bk_stop := Chip{text: "Stop"}
                            bk_send := Primary{text: "Send"}
                        }
                    }
                    preview_pane := View{visible: false width: Fill height: Fill flow: Down
                        preview_empty := View{width: Fill height: Fill flow: Down spacing: 6 padding: Inset{left: 16 right: 16 top: 16}
                            Strong{text: "Nothing to preview yet"}
                            Muted{text: "Click the Email or the Attachment cell of a row: its message and its PDF are read here, beside the books."}
                        }
                        email_pane := View{visible: false width: Fill height: Fill flow: Down
                            View{width: Fill height: 36 flow: Right spacing: 6 align: Align{y: 0.5} padding: Inset{left: 16 right: 8}
                                email_place := Muted{height: Fit max_lines: 1 text_overflow: Ellipsis draw_text.text_style: theme.font_regular{font_size: 9}}
                                open_in_mail := QuietButton{text: "Open in Mail" draw_text +: {color: theme.color_text} draw_icon.svg: crate_resource("self:resources/icons/outline_open.svg")}
                            }
                            Rule{}
                            email_scroll := ScrollYView{scroll_bars +: {scroll_bar_y: BkScrollBar{}} width: Fill height: Fill flow: Down
                                View{width: Fill height: Fit flow: Down spacing: 7 padding: Inset{left: 16 right: 16 top: 12 bottom: 24}
                                    email_subject := Strong{draw_text.text_style: theme.font_bold{font_size: 12.5}}
                                    email_from := Text{draw_text.text_style: theme.font_regular{font_size: 10}}
                                    email_to := Muted{draw_text.text_style: theme.font_regular{font_size: 9.5}}
                                    email_date := Muted{draw_text.text_style: theme.font_regular{font_size: 9}}
                                    Rule{}
                                    email_body := Html{selectable: true width: Fill height: Fit padding: 0 font_size: 10.5 font_color: theme.color_text paragraph_margin: Inset{top: 0.3 bottom: 0.5} draw_text.color: theme.color_text
                                        a := HtmlLink{color: theme.color_focus hover_color: theme.color_text pressed_color: theme.color_focus}
                                    }
                                    email_attachments := View{visible: false width: Fill height: Fit flow: Down spacing: 6
                                        Rule{}
                                        FieldName{text: "Attachments"}
                                        RoundedView{width: Fill height: Fit flow: Down spacing: 0 padding: 4 draw_bg +: {color: field_bg border_radius: 6}
                                            att0 := AttachmentRow{}
                                            att1 := AttachmentRow{}
                                            att2 := AttachmentRow{}
                                            att3 := AttachmentRow{}
                                            att4 := AttachmentRow{}
                                            att5 := AttachmentRow{}
                                            att6 := AttachmentRow{}
                                            att7 := AttachmentRow{}
                                            att_more := Muted{visible: false padding: Inset{left: 8 top: 4 bottom: 4}}
                                        }
                                    }
                                    email_status := Text{visible: false draw_text +: {color: error_text text_style: theme.font_regular{font_size: 9.5}}}
                                }
                            }
                        }
                        pdf_pane := View{visible: false width: Fill height: Fill flow: Down
                            View{width: Fill height: 36 flow: Right spacing: 6 align: Align{y: 0.5} padding: Inset{left: 8 right: 14}
                                pdf_back := QuietButton{text: "Back to Email" draw_text +: {color: theme.color_text} draw_icon.svg: crate_resource("self:resources/icons/back.svg")}
                                pdf_name := Strong{height: Fit max_lines: 1 text_overflow: Ellipsis}
                                pdf_pages := Muted{width: Fit height: Fit max_lines: 1 draw_text.text_style: theme.font_regular{font_size: 9}}
                            }
                            View{width: Fill height: Fit flow: Flow.Right{wrap: true} spacing: 4 padding: Inset{left: 14 right: 12 bottom: 8}
                                pdf_zoom_out := Chip{text: "−"}
                                pdf_zoom_reset := Chip{text: "100%"}
                                pdf_zoom_in := Chip{text: "+"}
                                pdf_open := Chip{text: "Open Externally"}
                            }
                            Rule{}
                            pdf_status := Muted{visible: false height: Fit padding: Inset{left: 16 right: 16 top: 12 bottom: 12}}
                            pdf_viewer := PdfView{}
                        }
                    }
                }
            }
        }
        // Bring the invoices of an AI virtual mailbox's spreadsheet into the
        // books: a dialog in this window.
        link_modal := Modal{
            content +: {
                link_card := RoundedView{width: 520 height: 470 flow: Down draw_bg +: {color: theme.color_bg_app border_radius: 10}
                    View{width: Fill height: 44 flow: Right spacing: 8 align: Align{y: 0.5} padding: Inset{left: 20 right: 10}
                        Strong{height: Fit max_lines: 1 text: "Link Invoice Sheets" draw_text.text_style: theme.font_bold{font_size: 13}}
                        link_cancel_x := QuietButton{width: 26 padding: 0 text: "×"}
                    }
                    Rule{}
                    View{width: Fill height: Fit flow: Down spacing: 6 padding: Inset{left: 20 right: 20 top: 12 bottom: 8}
                        Muted{text: "The invoices of a spreadsheet are added to the books with their email and attachment links. An invoice that is already here is left out."}
                        View{width: Fill height: 2}
                        FieldName{text: "Add to"}
                        View{width: Fill height: Fit flow: Flow.Right{wrap: true} spacing: 4
                            link_expenses := Choice{pick +: {text: "Money Out (Expenses)"} picked +: {text: "Money Out (Expenses)"}}
                            link_sales := Choice{pick +: {text: "Money In (Sales)"} picked +: {text: "Money In (Sales)"}}
                        }
                        View{width: Fill height: 2}
                        FieldName{text: "Spreadsheets of your AI virtual mailboxes"}
                    }
                    link_empty := Muted{visible: false height: Fit padding: Inset{left: 20 right: 20 top: 4 bottom: 4} text: "No spreadsheet yet. An AI virtual mailbox in Mail writes one; or browse to an .xlsx."}
                    link_files := PortalList{scroll_bar: BkScrollBar{} width: Fill height: Fill
                        File := LinkFile{}
                    }
                    Rule{}
                    View{width: Fill height: 50 flow: Right spacing: 8 align: Align{y: 0.5} padding: Inset{left: 14 right: 14}
                        link_browse := QuietButton{height: 30 text: "Browse .xlsx…" draw_text +: {color: theme.color_text}}
                        View{width: Fill height: 1}
                        link_cancel := QuietButton{height: 30 text: "Cancel"}
                    }
                }
            }
        }
    }
}

/// The signed-in account's places, as the mail window hands them over.
#[derive(Clone)]
pub struct BookkeepingContext {
    pub account_email: String,
    /// `None` without a Gmail sign-in: the books still open, mail that is
    /// not on this computer is out of reach.
    pub gmail_client: Option<Arc<GmailClient>>,
    /// Where the AI virtual mailboxes write their spreadsheets.
    pub mailboxes_dir: PathBuf,
    /// Where the bookkeeping workbooks are kept. Sign Out leaves it alone.
    pub bookkeeping_dir: PathBuf,
    /// The folder of the account's attachment cache.
    pub attachment_cache: PathBuf,
    /// The scanner's database and the mail cache, read for `search_mail`.
    pub scan_db: PathBuf,
    pub mail_db: PathBuf,
}

impl std::fmt::Debug for BookkeepingContext {
    /// Says whether someone is signed in, never who.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BookkeepingContext").field("signed_in", &self.gmail_client.is_some()).finish_non_exhaustive()
    }
}

/// One line of the assistant's transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ChatItem {
    User(String),
    Assistant(String),
    /// The tool calls of a stretch of the turn, behind one line.
    Tools { calls: Vec<ToolCall>, open: bool },
    Note(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ToolCall {
    name: String,
    /// `None` while it runs; then whether it failed and whether it wrote the workbook.
    done: Option<(bool, bool)>,
}

impl ToolCall {
    fn line(&self) -> String {
        match self.done {
            None => format!("… {}", self.name),
            Some((true, _)) => format!("✗ {}", self.name),
            Some((false, true)) => format!("✓ {} → wrote the books", self.name),
            Some((false, false)) => format!("✓ {}", self.name),
        }
    }
}

/// The one line the tools of a round stand behind.
fn tools_heading(calls: &[ToolCall], open: bool) -> String {
    let count = if calls.len() == 1 { "1 tool call".to_owned() } else { format!("{} tool calls", calls.len()) };
    let failed = calls.iter().filter(|call| matches!(call.done, Some((true, _)))).count();
    let state = match calls.iter().find(|call| call.done.is_none()) {
        Some(running) => format!("running {}", running.name),
        None if failed > 0 => format!("{failed} failed"),
        None => "done".to_owned(),
    };
    format!("{} {count} · {state}", if open { "▾" } else { "▸" })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SideTab {
    #[default]
    Assistant,
    Preview,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PreviewMode {
    #[default]
    Empty,
    Email,
    Pdf,
}

/// What the preview pane shows and what it still waits for.
#[derive(Default)]
struct Preview {
    mode: PreviewMode,
    /// `"Bank Transactions · row 5"`
    place: String,
    link: Option<BookkeepingLink>,
    email: Option<EmailPreviewData>,
    /// The request whose email is still to come.
    email_wait: Option<u64>,
    email_error: String,
    /// The request whose PDF is still to come, and the note shown meanwhile.
    pdf_wait: Option<u64>,
    pdf_note: String,
}

/// Requests of the window's own whose replies are still to come.
#[derive(Default)]
struct Awaited {
    open: Option<u64>,
    /// Statements being read; `true` for a PDF, which the local model reads.
    statements: Vec<(u64, bool)>,
    invoices: Vec<(u64, InvoiceKind)>,
}

/// Which link a cell of a data sheet stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkCell {
    Email,
    Attachment,
}

fn link_cell(sheet: &str, col: usize) -> Option<LinkCell> {
    let (email, attachment) = if sheet.eq_ignore_ascii_case(SHEET_BANK) {
        (bank_col::EMAIL, bank_col::ATTACHMENT)
    } else if sheet.eq_ignore_ascii_case(SHEET_SALES) || sheet.eq_ignore_ascii_case(SHEET_EXPENSES) {
        (invoice_col::EMAIL, invoice_col::ATTACHMENT)
    } else {
        return None;
    };
    (col == email).then_some(LinkCell::Email).or((col == attachment).then_some(LinkCell::Attachment))
}

/// The file a row's record names, when it is a PDF the attachment cache
/// keeps: a path typed into the hidden sheet could point anywhere.
fn cached_pdf(local_pdf_path: &str, cache_dir: &Path) -> Option<PathBuf> {
    let path = PathBuf::from(local_pdf_path);
    let inside = !local_pdf_path.is_empty() && !cache_dir.as_os_str().is_empty() && path.starts_with(cache_dir) && path.components().all(|part| !matches!(part, Component::ParentDir));
    let is_pdf = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
    (inside && is_pdf && AttachmentCache::is_kept_file(&path)).then_some(path)
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |name| name.to_string_lossy().into_owned())
}

fn has_extension(path: &Path, wanted: &str) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case(wanted))
}

fn this_year() -> i32 {
    makepad_civil_time::year_of(makepad_civil_time::local_now().day_number())
}

fn size_label(bytes: u64) -> String {
    match bytes {
        0 => String::new(),
        1..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{} KB", bytes.div_ceil(1024)),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

/// The spreadsheets of a folder, by name. One directory listing.
fn xlsx_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| has_extension(path, "xlsx") && !file_name(path).starts_with(['.', '~']))
        .collect();
    files.sort();
    files
}

/// A name in `dir` for a new workbook of `year` that no file has yet.
fn free_workbook_path(dir: &Path, year: i32) -> PathBuf {
    let mut path = dir.join(format!("Bookkeeping {year}.xlsx"));
    let mut copy = 2;
    while path.exists() {
        path = dir.join(format!("Bookkeeping {year} ({copy}).xlsx"));
        copy += 1;
    }
    path
}

#[derive(Script, ScriptHook, Widget)]
pub struct BookkeepingView {
    #[deref]
    view: View,
    #[rust]
    ctx: Option<BookkeepingContext>,
    /// The assistant's turns and the I/O worker. `None` until the mail
    /// window opened the books, and after `shutdown`.
    #[rust]
    controller: Option<BookkeepingTurnController>,
    #[rust]
    started: bool,
    /// The file the workbook on screen is written to.
    #[rust]
    path: Option<PathBuf>,
    /// The fiscal year and the quarter on screen; no quarter is the whole year.
    #[rust]
    year: i32,
    #[rust]
    quarter: Option<u8>,
    /// The years the year menu offers, newest first.
    #[rust]
    years: Vec<i32>,
    /// The workbook has edits its file does not.
    #[rust]
    dirty: bool,
    /// When those edits are written.
    #[rust]
    save_at: Option<Instant>,
    #[rust]
    save_timer: Timer,
    #[rust]
    retry_timer: Timer,
    /// The save whose reply is still to come.
    #[rust]
    saving: Option<u64>,
    /// Requests the worker has not taken yet: sent again on a later wake.
    #[rust]
    outbox: VecDeque<IoRequest>,
    #[rust]
    queue_full: bool,
    #[rust]
    awaited: Awaited,
    /// Replies that write the workbook, kept while the assistant has it.
    #[rust]
    deferred: Vec<IoReply>,
    #[rust]
    chat: Vec<ChatItem>,
    #[rust]
    was_busy: bool,
    /// Undo steps the assistant made that are still the last ones.
    #[rust]
    ai_undo_steps: usize,
    #[rust]
    offer_compact: bool,
    #[rust]
    route: String,
    #[rust(true)]
    sidebar_open: bool,
    #[rust]
    side_tab: SideTab,
    #[rust]
    preview: Preview,
    #[rust]
    pdf: PdfPreview,
    #[rust]
    pdf_first: usize,
    /// The window's width at its last frame, and the sidebar's.
    #[rust]
    width: f64,
    #[rust]
    sidebar_w: f64,
    /// The dialog's target: sales, else expenses.
    #[rust]
    link_sales: bool,
    #[rust]
    link_files: Vec<PathBuf>,
    #[rust]
    status: String,
    #[rust]
    status_is_error: bool,
}

// The books: opening, saving, and what the toolbar does to them.
impl BookkeepingView {
    fn sheets(&mut self, cx: &mut Cx) -> MpSheetsRef {
        self.view.widget(cx, ids!(sheets)).as_mp_sheets()
    }

    fn is_busy(&self) -> bool {
        self.controller.as_ref().is_some_and(|controller| controller.is_busy())
    }

    fn period(&self) -> Option<QuarterPeriod> {
        self.quarter.map(|quarter| QuarterPeriod { year: self.year, quarter })
    }

    /// `"2023 Q1"`, or `"2023"` for the whole year.
    fn period_label(&self) -> String {
        self.period().map_or_else(|| self.year.to_string(), QuarterPeriod::label)
    }

    /// Open the books for the account of `ctx`. Called by the mail window
    /// each time it shows this one; the same account keeps what is here.
    ///
    /// Cost: the first call lists the bookkeeping folder (one directory
    /// listing) and asks the worker for its newest workbook.
    pub fn configure_context(&mut self, cx: &mut Cx, ctx: BookkeepingContext) {
        let same = self.controller.is_some()
            && self.ctx.as_ref().is_some_and(|old| old.account_email == ctx.account_email && old.bookkeeping_dir == ctx.bookkeeping_dir && old.gmail_client.is_some() == ctx.gmail_client.is_some());
        if same {
            self.view.redraw(cx);
            return;
        }
        let deps = IoDeps::for_paths(ctx.gmail_client.as_deref(), ctx.scan_db.clone(), ctx.mail_db.clone(), ctx.attachment_cache.clone(), &ctx.account_email);
        let wake: WakeHook = Arc::new(SignalToUI::set_ui_signal);
        self.install(cx, ctx, Box::new(HubBookkeepingAgent::new(Some(wake))), deps);
    }

    /// Take a new assistant and worker; the ones before are ended first,
    /// with the edits they still owed. The workbook on screen stays.
    fn install(&mut self, cx: &mut Cx, ctx: BookkeepingContext, agent: Box<dyn BookkeepingAgentBackend>, deps: IoDeps) {
        self.close_controller(cx);
        if !self.started {
            self.started = true;
            self.year = this_year();
            self.sheets(cx).set_embedded_mode(cx, true);
        }
        let wake: WakeHook = Arc::new(SignalToUI::set_ui_signal);
        self.controller = Some(BookkeepingTurnController::new(agent, BookkeepingIoWorker::start(deps, Some(wake))));
        self.chat.clear();
        (self.offer_compact, self.ai_undo_steps) = (false, 0);
        self.route.clear();
        self.close_preview(cx);
        let dir = ctx.bookkeeping_dir.clone();
        let email = ctx.account_email.clone();
        self.ctx = Some(ctx);
        if self.path.is_none() {
            // Empty books at once, and over them the newest workbook of the folder once it is read.
            let year = this_year();
            self.show_workbook(cx, new_bookkeeping_workbook(year, "EUR", &email), free_workbook_path(&dir, year), year);
            let newest = xlsx_files(&dir).into_iter().filter_map(|path| Some((std::fs::metadata(&path).ok()?.modified().ok()?, path))).max();
            if let Some((_, path)) = newest {
                self.request_open(cx, path);
            }
        }
        self.set_status(cx, "", false);
        self.refresh(cx);
    }

    /// The mail window is signing the account out: the Gmail call in
    /// flight is dropped and the worker ended before the account's caches
    /// go. The books stay open, offline; their `.xlsx` is never deleted.
    pub fn clear_mail_client(&mut self, cx: &mut Cx) {
        let (Some(mut ctx), true) = (self.ctx.clone(), self.controller.is_some()) else { return };
        ctx.gmail_client = None;
        let deps = IoDeps { mail: None, cache: None, attachments: AttachmentCache::at_dir(ctx.attachment_cache.clone()), statement_model: Box::new(HubStatementModel::new()) };
        let wake: WakeHook = Arc::new(SignalToUI::set_ui_signal);
        self.install(cx, ctx, Box::new(HubBookkeepingAgent::new(Some(wake))), deps);
        self.set_status(cx, "Signed out of Mail: the books stay here. Emails and attachments are out of reach until you sign in again.", false);
    }

    /// The window is hidden: the assistant's turn and a PDF statement
    /// being read are stopped, and edits that wait are sent to be written.
    pub fn flush_and_pause(&mut self, cx: &mut Cx) {
        if let Some(controller) = self.controller.as_mut() {
            controller.cancel();
            controller.cancel_statement();
        }
        self.poll(cx);
        self.save_now(cx);
        if self.preview.mode == PreviewMode::Pdf {
            self.pdf_back(cx);
        }
        self.pdf.close();
    }

    /// The app is going: the turn is stopped, the worker is ended and
    /// waited for, and the workbook on disk is the one on screen.
    pub fn shutdown(&mut self, cx: &mut Cx) {
        self.close_controller(cx);
        self.pdf.close();
        cx.stop_timer(self.save_timer);
        cx.stop_timer(self.retry_timer);
    }

    /// End the assistant and the worker and wait for the worker. Saves it
    /// could not take are written here, after its own.
    fn close_controller(&mut self, cx: &mut Cx) {
        // (the save takes its id from the controller that goes)
        let save = self.take_save(cx);
        let Some(mut controller) = self.controller.take() else { return };
        controller.cancel();
        self.outbox.extend(save);
        let mut late = Vec::new();
        // Mail and PDF requests end with the worker; only the saves are owed.
        for request in self.outbox.drain(..).filter(|request| matches!(request, IoRequest::SaveWorkbookAtomic { .. })) {
            if let Err(SubmitError::Full(IoRequest::SaveWorkbookAtomic { path, workbook, .. }) | SubmitError::Stopped(IoRequest::SaveWorkbookAtomic { path, workbook, .. })) = controller.submit_io(request) {
                late.push((path, workbook));
            }
        }
        controller.shutdown_and_join();
        for (path, workbook) in late {
            if let Err(error) = save_bookkeeping_workbook(&path, &workbook.into_workbook()) {
                log!("mail: the books could not be saved ({error})");
            }
        }
        (self.awaited, self.saving, self.queue_full) = (Awaited::default(), None, false);
        self.deferred.clear();
        if std::mem::take(&mut self.was_busy) {
            self.sheets(cx).set_read_only(cx, false);
        }
    }

    /// An id for a request of the window's own; `None` before the books were opened.
    fn next_id(&mut self) -> Option<u64> {
        self.controller.as_mut().map(|controller| controller.next_io_id())
    }

    /// Hand the worker what waits for it. A request that does not fit
    /// stays first in line and is sent again after a short timeout.
    fn flush_outbox(&mut self, cx: &mut Cx) {
        let Some(controller) = self.controller.as_mut() else { return };
        while let Some(request) = self.outbox.pop_front() {
            match controller.submit_io(request) {
                Ok(()) => self.queue_full = false,
                Err(SubmitError::Full(request)) => {
                    self.outbox.push_front(request);
                    if !std::mem::replace(&mut self.queue_full, true) {
                        log!("mail: the bookkeeping worker's queue is full; its requests wait");
                    }
                    cx.stop_timer(self.retry_timer);
                    self.retry_timer = cx.start_timeout(0.1);
                    break;
                }
                // The worker's thread is gone: a save is written here, slowly, rather than lost.
                Err(SubmitError::Stopped(IoRequest::SaveWorkbookAtomic { id, path, workbook })) => {
                    let result = save_bookkeeping_workbook(&path, &workbook.into_workbook());
                    self.deferred.push(IoReply::Saved { id, path, result });
                }
                Err(SubmitError::Stopped(_)) => {
                    (self.status, self.status_is_error) = ("The bookkeeping worker has stopped. Close this window and open it again from Mail.".to_owned(), true);
                }
            }
        }
    }

    /// Put `wb` on screen as the workbook of `path`.
    fn show_workbook(&mut self, cx: &mut Cx, wb: Workbook, path: PathBuf, year: i32) {
        self.sheets(cx).set_workbook(cx, wb);
        (self.path, self.year, self.quarter) = (Some(path), year, None);
        (self.dirty, self.save_at, self.ai_undo_steps) = (false, None, 0);
        self.years.clear();
        self.refresh(cx);
    }

    /// Ask the worker for the workbook of `path`; it takes the place of
    /// the one on screen when it is read.
    fn request_open(&mut self, cx: &mut Cx, path: PathBuf) {
        let Some(id) = self.next_id() else { return };
        self.awaited.open = Some(id);
        self.set_status(cx, &format!("Opening {}…", file_name(&path)), false);
        self.outbox.push_back(IoRequest::LoadWorkbook { id, path, upgrade: true });
    }

    /// The person changed the workbook, or something did for them: its
    /// file follows after [`SAVE_DEBOUNCE`] without another change.
    fn mark_dirty(&mut self, cx: &mut Cx) {
        self.dirty = true;
        self.save_at = Some(Instant::now() + SAVE_DEBOUNCE);
        cx.stop_timer(self.save_timer);
        self.save_timer = cx.start_timeout(SAVE_DEBOUNCE.as_secs_f64());
        self.show_file(cx);
    }

    /// The save of the workbook as it is now, when it has edits its file does not.
    ///
    /// Cost: one copy of every cell that holds something, on this thread;
    /// the `.xlsx` is written by the worker.
    fn take_save(&mut self, cx: &mut Cx) -> Option<IoRequest> {
        if !self.dirty {
            return None;
        }
        let path = self.path.clone()?;
        let workbook = self.sheets(cx).workbook().map(|wb| SendWorkbook::from_workbook(&wb))?;
        let id = self.next_id()?;
        (self.dirty, self.save_at, self.saving) = (false, None, Some(id));
        cx.stop_timer(self.save_timer);
        Some(IoRequest::SaveWorkbookAtomic { id, path, workbook })
    }

    fn save_now(&mut self, cx: &mut Cx) {
        if let Some(save) = self.take_save(cx) {
            self.outbox.push_back(save);
            self.flush_outbox(cx);
            self.show_file(cx);
        }
    }

    fn set_status(&mut self, cx: &mut Cx, text: &str, is_error: bool) {
        (self.status, self.status_is_error) = (text.to_owned(), is_error);
        self.show_status(cx);
    }

    fn show_status(&mut self, cx: &mut Cx) {
        let error = self.status_is_error;
        self.view.widget(cx, ids!(status)).set_visible(cx, !error);
        self.view.widget(cx, ids!(status_error)).set_visible(cx, error);
        self.view.label(cx, if error { ids!(status_error) } else { ids!(status) }).set_text(cx, &self.status);
        self.view.redraw(cx);
    }

    /// The file's name and whether it holds what is on screen.
    fn show_file(&mut self, cx: &mut Cx) {
        let name = self.path.as_deref().map(file_name).unwrap_or_default();
        let state = if self.saving.is_some() {
            "Saving…"
        } else if self.dirty {
            "Edited"
        } else if self.path.as_ref().is_some_and(|path| path.exists()) {
            "Saved"
        } else {
            "Not saved yet"
        };
        self.view.label(cx, ids!(file)).set_text(cx, &format!("{name} · {state}"));
        self.view.redraw(cx);
    }

    /// Run `change` on the workbook and show what it did. `None` before a workbook is there.
    fn change_books<R>(&mut self, cx: &mut Cx, change: impl FnOnce(&mut Workbook) -> R) -> Option<R> {
        let sheets = self.sheets(cx);
        let result = change(&mut *sheets.workbook_mut()?);
        sheets.notify_workbook_changed(cx);
        self.ai_undo_steps = 0;
        self.mark_dirty(cx);
        self.show_pill(cx);
        self.show_assistant(cx);
        Some(result)
    }

    /// The audit readiness of the period on screen. One pass over the bank rows and the invoices.
    fn show_pill(&mut self, cx: &mut Cx) {
        let filter = self.period().map(QuarterPeriod::label);
        let Some(ready) = self.sheets(cx).workbook().map(|wb| compute_audit_readiness(&wb, filter.as_deref())) else { return };
        let done = ready.total_tx > 0
            && ready.needs_review == 0
            && ready.missing_invoice == 0
            && ready.icp_3b_missing_or_invalid_vat_id == 0
            && ready.eu_non_eu_mismatches == 0
            && ready.direction_category_mismatches == 0;
        self.view.widget(cx, ids!(pill_ready)).set_visible(cx, done);
        self.view.widget(cx, ids!(pill_open)).set_visible(cx, !done);
        self.view.label(cx, ids!(audit_pill)).set_text(cx, &ready.pill_text());
        self.view.redraw(cx);
    }

    fn set_choice(&mut self, cx: &mut Cx, path: &[LiveId], on: bool) {
        let choice = self.view.widget(cx, path);
        if on {
            // It goes out of sight with the pointer and the focus on it, and
            // hears neither leave: without this it comes back lit.
            if let Some(mut pick) = choice.button(cx, ids!(pick)).borrow_mut() {
                pick.animator_cut(cx, ids!(hover.off));
                pick.animator_cut(cx, ids!(focus.off));
            }
        }
        choice.widget(cx, ids!(pick)).set_visible(cx, !on);
        choice.widget(cx, ids!(picked)).set_visible(cx, on);
    }

    fn choice_clicked(&self, cx: &mut Cx, path: &[LiveId], actions: &Actions) -> bool {
        let choice = self.view.widget(cx, path);
        choice.button(cx, ids!(pick)).clicked(actions) || choice.button(cx, ids!(picked)).clicked(actions)
    }

    /// The year menu, the quarter choices and what follows the period.
    fn show_period(&mut self, cx: &mut Cx) {
        if !self.years.contains(&self.year) {
            let now = this_year();
            let mut years: Vec<i32> = (now - 7..=now + 1).chain([self.year]).collect();
            years.sort_unstable_by(|a, b| b.cmp(a));
            years.dedup();
            self.years = years;
            self.view.drop_down(cx, ids!(bk_year)).set_labels(cx, self.years.iter().map(i32::to_string).collect());
        }
        if let Some(index) = self.years.iter().position(|year| *year == self.year) {
            self.view.drop_down(cx, ids!(bk_year)).set_selected_item(cx, index);
        }
        let quarters: [(&[LiveId], Option<u8>); 5] = [(ids!(bk_q1), Some(1)), (ids!(bk_q2), Some(2)), (ids!(bk_q3), Some(3)), (ids!(bk_q4), Some(4)), (ids!(bk_whole_year), None)];
        for (path, quarter) in quarters {
            self.set_choice(cx, path, quarter == self.quarter);
        }
        let check = match self.quarter {
            Some(quarter) => format!("Check Q{quarter} VAT"),
            None => format!("Check {} VAT", self.year),
        };
        self.view.button(cx, ids!(chip_check_vat)).set_text(cx, &check);
    }

    /// Everything the view shows of its own state.
    fn refresh(&mut self, cx: &mut Cx) {
        self.show_period(cx);
        self.show_pill(cx);
        self.show_file(cx);
        self.show_status(cx);
        self.show_side(cx);
        self.show_assistant(cx);
        self.show_preview(cx);
        self.show_busy(cx);
    }

    /// The sheet is the assistant's while it works, and the person's again after.
    fn show_busy(&mut self, cx: &mut Cx) {
        let busy = self.is_busy();
        if busy != self.was_busy {
            self.was_busy = busy;
            self.sheets(cx).set_read_only(cx, busy);
            let tools: [&[LiveId]; 7] = [ids!(bk_new), ids!(bk_open), ids!(bk_import), ids!(bk_link), ids!(bk_auto_match), ids!(bk_send), ids!(bk_new_chat)];
            for path in tools {
                self.view.button(cx, path).set_enabled(cx, !busy);
            }
            self.view.widget(cx, ids!(bk_year)).set_disabled(cx, busy);
        }
        let reading = self.awaited.statements.iter().any(|(_, pdf)| *pdf);
        self.view.widget(cx, ids!(working)).set_visible(cx, busy || reading);
        self.view.label(cx, ids!(working_text)).set_text(cx, if busy { "Qwen working… the sheet is read-only" } else { "Qwen is reading the PDF statement…" });
        self.view.button(cx, ids!(bk_stop)).set_enabled(cx, busy);
        self.view.redraw(cx);
    }

    /// A new, empty workbook for this year takes the place of the one on screen.
    fn new_workbook(&mut self, cx: &mut Cx) {
        let Some(ctx) = self.ctx.clone() else { return };
        self.save_now(cx);
        let year = this_year();
        self.show_workbook(cx, new_bookkeeping_workbook(year, "EUR", &ctx.account_email), free_workbook_path(&ctx.bookkeeping_dir, year), year);
        // Its file appears at once, so that Reveal and the next start find it.
        self.mark_dirty(cx);
        self.set_status(cx, "", false);
    }

    fn open_dialog(&mut self, cx: &mut Cx, id: LiveId, title: &str, dir: Option<PathBuf>, filter: (&str, &[&str]), multiple: bool) {
        let mut dialog = FileDialog::new().set_id(id).set_title(title.to_owned()).set_multiple(multiple).add_filter(filter.0.to_owned(), filter.1.iter().map(|ext| (*ext).to_owned()).collect());
        if let Some(dir) = dir.filter(|dir| dir.is_dir()) {
            dialog = dialog.set_location(dir);
        }
        cx.open_select_file_dialog(dialog);
    }

    /// A file dialog of this view was answered.
    fn dialog_answer(&mut self, cx: &mut Cx, answer: &FileDialogAction) {
        let FileDialogAction::FileSelected { id, paths } = answer else { return };
        if *id == DIALOG_STATEMENT {
            for path in paths {
                self.import_statement(cx, path.clone());
            }
        } else if *id == DIALOG_OPEN {
            if let Some(path) = paths.first() {
                self.save_now(cx);
                self.request_open(cx, path.clone());
            }
        } else if *id == DIALOG_INVOICES {
            self.view.modal(cx, ids!(link_modal)).close(cx);
            for path in paths {
                self.link_invoices(cx, path.clone());
            }
        }
    }

    /// Have the worker read a bank statement; its rows come in with `statement_read`.
    fn import_statement(&mut self, cx: &mut Cx, path: PathBuf) {
        let Some(id) = self.next_id() else { return };
        let pdf = has_extension(&path, "pdf");
        self.awaited.statements.push((id, pdf));
        self.set_status(cx, &format!("Reading {}…", file_name(&path)), false);
        self.outbox.push_back(if pdf { IoRequest::ExtractPdfStatement { id, path } } else { IoRequest::ParseStatement { id, path } });
        self.show_busy(cx);
    }

    /// A statement was read: its transactions are added, and the rows
    /// that an invoice settles for certain are matched at once.
    fn statement_read(&mut self, cx: &mut Cx, path: &Path, result: Result<StatementParseReport, StatementError>) {
        let name = file_name(path);
        let report = match result {
            Ok(report) => report,
            Err(error @ (StatementError::Import(_) | StatementError::Cancelled)) => return self.set_status(cx, &error.to_string(), !matches!(error, StatementError::Cancelled)),
            Err(error) => return self.set_status(cx, &format!("{name}: {error}"), true),
        };
        let done = self.change_books(cx, |wb| {
            // The first statement of empty books says which year they are for.
            let first = existing_tx_ids(wb).is_empty();
            let year = report.transactions.first().and_then(|tx| tx.booking_date.get(..4)?.parse::<i32>().ok());
            let year = year.filter(|year| first && fiscal_year(wb) != Some(*year));
            if let Some(year) = year {
                set_fiscal_year(wb, year);
            }
            let added = import_bank_transactions(wb, &report.transactions);
            (added, apply_deterministic_match_pass(wb, None), year)
        });
        let Some((added, matched, year)) = done else { return };
        if let Some(year) = year {
            self.year = year;
            self.show_period(cx);
            self.show_pill(cx);
        }
        let mut text = format!(
            "{name}: {} added, {} already here · {} auto-matched, {} to review, {} missing an invoice",
            added.added, added.skipped_duplicates, matched.auto_matched, matched.flagged_review, matched.flagged_missing
        );
        if report.skipped_pending > 0 {
            text.push_str(&format!(" · {} pending left out", report.skipped_pending));
        }
        if let Some(warning) = added.warnings.first().or(report.warnings.first()) {
            text.push_str(&format!(" · {warning}"));
        }
        self.set_status(cx, &text, false);
    }

    /// Have the worker read the spreadsheet of an AI virtual mailbox.
    fn link_invoices(&mut self, cx: &mut Cx, path: PathBuf) {
        let Some(id) = self.next_id() else { return };
        let kind = if self.link_sales { InvoiceKind::Sales } else { InvoiceKind::Expenses };
        self.awaited.invoices.push((id, kind));
        self.set_status(cx, &format!("Reading {}…", file_name(&path)), false);
        self.outbox.push_back(IoRequest::LoadWorkbook { id, path, upgrade: false });
    }

    fn invoices_read(&mut self, cx: &mut Cx, path: &Path, kind: InvoiceKind, result: Result<LoadedWorkbook, String>) {
        let name = file_name(path);
        let source = match result {
            Ok(loaded) => loaded.workbook.into_workbook(),
            Err(error) => return self.set_status(cx, &error, true),
        };
        match self.change_books(cx, |wb| import_virtual_mailbox_workbook(wb, &source, &name, kind)) {
            Some(Ok(added)) => {
                let mut text = format!("{name}: {} invoices added to {}, {} already here", added.added, kind.sheet_name(), added.skipped_duplicates);
                if let Some(warning) = added.warnings.first() {
                    text.push_str(&format!(" · {warning}"));
                }
                self.set_status(cx, &text, false);
            }
            Some(Err(error)) => self.set_status(cx, &format!("{name}: {error}"), true),
            None => {}
        }
    }

    /// The dialog that picks an invoice spreadsheet. One directory listing.
    fn open_link_modal(&mut self, cx: &mut Cx) {
        let Some(ctx) = &self.ctx else { return };
        self.link_files = xlsx_files(&ctx.mailboxes_dir);
        self.view.widget(cx, ids!(link_empty)).set_visible(cx, self.link_files.is_empty());
        self.show_link_target(cx);
        self.view.modal(cx, ids!(link_modal)).open(cx);
    }

    fn show_link_target(&mut self, cx: &mut Cx) {
        let sales = self.link_sales;
        self.set_choice(cx, ids!(link_expenses), !sales);
        self.set_choice(cx, ids!(link_sales), sales);
        self.view.redraw(cx);
    }

    fn auto_match(&mut self, cx: &mut Cx) {
        let filter = self.period().map(QuarterPeriod::label);
        let Some(report) = self.change_books(cx, |wb| apply_deterministic_match_pass(wb, filter.as_deref())) else { return };
        self.set_status(
            cx,
            &format!("{}: {} auto-matched, {} to review, {} missing an invoice, {} transfers", self.period_label(), report.auto_matched, report.flagged_review, report.flagged_missing, report.transfer_candidates),
            false,
        );
    }

    fn set_year(&mut self, cx: &mut Cx, year: i32) {
        if year == self.year {
            return;
        }
        self.year = year;
        self.change_books(cx, |wb| set_fiscal_year(wb, year));
        self.show_period(cx);
        self.show_pill(cx);
    }

    fn set_quarter(&mut self, cx: &mut Cx, quarter: Option<u8>) {
        self.quarter = quarter;
        self.show_period(cx);
        self.show_pill(cx);
    }

    /// Show the workbook's folder in the system's file browser.
    fn reveal(&mut self, cx: &mut Cx) {
        self.save_now(cx);
        let folder = self.path.as_deref().and_then(Path::parent).map(Path::to_path_buf).or_else(|| self.ctx.as_ref().map(|ctx| ctx.bookkeeping_dir.clone()));
        match folder.filter(|folder| folder.is_dir()) {
            Some(folder) => open_folder(cx, &folder),
            None => self.set_status(cx, "The workbook has no file yet: it is written with its first change.", false),
        }
    }
}

// The assistant.
impl BookkeepingView {
    /// Send the person's request to Qwen.
    fn send_chat(&mut self, cx: &mut Cx, text: &str) {
        let text = text.trim();
        if text.is_empty() || self.is_busy() {
            return;
        }
        let period = self.period();
        let sheets = self.sheets(cx);
        let started = match (self.controller.as_mut(), sheets.workbook()) {
            (Some(controller), Some(wb)) => controller.start_user_turn(&wb, text, period),
            _ => false,
        };
        if !started {
            return;
        }
        self.chat.push(ChatItem::User(text.to_owned()));
        self.offer_compact = false;
        self.view.text_input(cx, ids!(chat_input)).set_text(cx, "");
        self.show_side_tab(cx, SideTab::Assistant);
        self.show_assistant(cx);
        self.show_busy(cx);
    }

    /// After the conversation outgrew the model: go on from the books as they are.
    fn compact_and_continue(&mut self, cx: &mut Cx) {
        let period = self.period();
        let sheets = self.sheets(cx);
        let started = match (self.controller.as_mut(), sheets.workbook_mut()) {
            (Some(controller), Some(mut wb)) => controller.compact_and_continue(&mut wb, period),
            _ => false,
        };
        if started {
            self.offer_compact = false;
            self.chat.push(ChatItem::Note("The conversation was shortened; what was written to the books is kept.".to_owned()));
            self.show_assistant(cx);
            self.show_busy(cx);
        }
    }

    fn new_chat(&mut self, cx: &mut Cx) {
        if let Some(controller) = self.controller.as_mut() {
            controller.new_chat();
        }
        self.chat.clear();
        self.offer_compact = false;
        self.show_assistant(cx);
    }

    /// Take back the last thing the assistant wrote.
    fn undo_ai(&mut self, cx: &mut Cx) {
        if self.ai_undo_steps == 0 || self.is_busy() {
            return;
        }
        let sheets = self.sheets(cx);
        if !sheets.workbook_mut().is_some_and(|mut wb| wb.undo()) {
            return;
        }
        sheets.notify_workbook_changed(cx);
        self.ai_undo_steps -= 1;
        self.mark_dirty(cx);
        self.show_pill(cx);
        self.show_assistant(cx);
    }

    /// The transcript's last line, when it is the tools of the round at hand.
    fn tools_line(&mut self) -> &mut Vec<ToolCall> {
        if !matches!(self.chat.last(), Some(ChatItem::Tools { .. })) {
            self.chat.push(ChatItem::Tools { calls: Vec::new(), open: false });
        }
        match self.chat.last_mut() {
            Some(ChatItem::Tools { calls, .. }) => calls,
            _ => unreachable!("a tools line was just made the last one"),
        }
    }

    fn on_turn_event(&mut self, cx: &mut Cx, event: BookkeepingTurnEvent) {
        match event {
            BookkeepingTurnEvent::Status(text) => self.route = text,
            BookkeepingTurnEvent::Delta(text) => match self.chat.last_mut() {
                Some(ChatItem::Assistant(answer)) => answer.push_str(&text),
                _ => self.chat.push(ChatItem::Assistant(text)),
            },
            BookkeepingTurnEvent::ToolStarted { name } => self.tools_line().push(ToolCall { name, done: None }),
            BookkeepingTurnEvent::ToolFinished { name, is_error, modified } => {
                let calls = self.tools_line();
                match calls.iter_mut().find(|call| call.name == name && call.done.is_none()) {
                    Some(call) => call.done = Some((is_error, modified)),
                    None => calls.push(ToolCall { name, done: Some((is_error, modified)) }),
                }
                if modified {
                    // One undo step of the assistant's: the grid and the pill follow it.
                    self.sheets(cx).notify_workbook_changed(cx);
                    self.ai_undo_steps += 1;
                    self.dirty = true;
                    self.show_pill(cx);
                }
            }
            BookkeepingTurnEvent::Finished { outcome, workbook_modified, route_label } => {
                self.route = route_label;
                let note = match outcome {
                    TurnOutcome::Done => None,
                    TurnOutcome::Cancelled => Some("Stopped. What was written stays, and Undo AI takes it back.".to_owned()),
                    TurnOutcome::RoundLimit => Some("Qwen used all its tool rounds for one request. What it wrote stays; ask it to go on.".to_owned()),
                    TurnOutcome::ContextFull => {
                        self.offer_compact = true;
                        None
                    }
                    TurnOutcome::ToolsUnsupported(why) | TurnOutcome::Failed(why) => Some(why),
                };
                self.chat.extend(note.map(ChatItem::Note));
                if workbook_modified || self.dirty {
                    self.mark_dirty(cx);
                }
                self.show_busy(cx);
                // What was read while the assistant had the books comes in now.
                for reply in std::mem::take(&mut self.deferred) {
                    self.on_io(cx, reply);
                }
            }
            BookkeepingTurnEvent::Io(reply) => return self.on_io(cx, reply),
        }
        self.show_assistant(cx);
    }

    /// The transcript, the chips and the route line.
    fn show_assistant(&mut self, cx: &mut Cx) {
        let empty = self.chat.is_empty();
        self.view.widget(cx, ids!(chat_empty)).set_visible(cx, empty);
        self.view.widget(cx, ids!(chat_box)).set_visible(cx, !empty);
        self.view.widget(cx, ids!(compact_row)).set_visible(cx, self.offer_compact);
        self.view.button(cx, ids!(chip_undo_ai)).set_enabled(cx, self.ai_undo_steps > 0 && !self.is_busy());
        self.view.label(cx, ids!(route)).set_text(cx, &self.route);
        self.view.portal_list(cx, ids!(chat)).set_tail_range(true);
        self.view.redraw(cx);
    }
}

// The sidebar and the preview of a row's email and PDF.
impl BookkeepingView {
    fn show_side_tab(&mut self, cx: &mut Cx, tab: SideTab) {
        (self.sidebar_open, self.side_tab) = (true, tab);
        self.show_side(cx);
    }

    fn show_side(&mut self, cx: &mut Cx) {
        let (open, preview) = (self.sidebar_open, self.side_tab == SideTab::Preview);
        self.view.widget(cx, ids!(sidebar)).set_visible(cx, open);
        self.view.widget(cx, ids!(side_rule)).set_visible(cx, open);
        self.view.widget(cx, ids!(ai_pane)).set_visible(cx, !preview);
        self.view.widget(cx, ids!(preview_pane)).set_visible(cx, preview);
        self.set_choice(cx, ids!(tab_ai), !preview);
        self.set_choice(cx, ids!(tab_preview), preview);
        self.view.button(cx, ids!(bk_ai_pane)).set_text(cx, if open { "AI Pane ▸" } else { "◂ AI Pane" });
        self.layout(cx);
        self.view.redraw(cx);
    }

    /// The sidebar is the last column and takes what the sheet leaves: a
    /// PDF page's shapes are drawn at exact window positions, and a column
    /// that is placed after a filling one would leave them behind.
    fn layout(&mut self, cx: &mut Cx) {
        let width = if self.width > 0.0 { self.width } else { 1520.0 };
        self.sidebar_w = (width * 0.34).clamp(300.0, SIDEBAR_W).round();
        let sheet = if self.sidebar_open { Size::Fixed((width - self.sidebar_w - 1.0).max(240.0)) } else { Size::fill() };
        if let Some(mut view) = self.view.view(cx, ids!(sheet_column)).borrow_mut() {
            view.walk.width = sheet;
        }
        if let Some(mut view) = self.view.view(cx, ids!(sidebar)).borrow_mut() {
            view.walk.width = Size::fill();
        }
    }

    fn close_preview(&mut self, cx: &mut Cx) {
        self.pdf.close();
        self.preview = Preview::default();
        self.show_preview(cx);
    }

    /// A press on a cell: an Email or an Attachment cell shows what it links.
    fn cell_clicked(&mut self, cx: &mut Cx, sheet: &str, pos: (usize, usize)) {
        let Some(cell) = link_cell(sheet, pos.1).filter(|_| pos.0 > 0) else { return };
        let Some(link) = self.sheets(cx).workbook().and_then(|wb| resolve_row_link(&wb, sheet, pos.0 + 1)) else { return };
        if link.msg_key.is_empty() && link.local_pdf_path.is_empty() {
            return;
        }
        self.preview.place = format!("{sheet} · row {}", pos.0 + 1);
        self.show_side_tab(cx, SideTab::Preview);
        match cell {
            LinkCell::Email => self.preview_email(cx, link),
            LinkCell::Attachment => self.preview_attachment(cx, link),
        }
    }

    /// Read the email of a row in the preview pane.
    fn preview_email(&mut self, cx: &mut Cx, link: BookkeepingLink) {
        self.preview.mode = PreviewMode::Email;
        self.preview.pdf_wait = None;
        self.pdf.close();
        let loaded = self.preview.email.as_ref().is_some_and(|email| email.msg_key == link.msg_key);
        if !loaded {
            (self.preview.email, self.preview.email_wait) = (None, None);
            self.preview.email_error.clear();
            if link.msg_key.is_empty() {
                self.preview.email_error = "This row has a file and no email.".to_owned();
            } else if let Some(id) = self.next_id() {
                self.preview.email_wait = Some(id);
                self.outbox.push_back(IoRequest::FetchEmailPreview { id, msg_key: link.msg_key.clone() });
            }
            self.view.view(cx, ids!(email_scroll)).set_scroll_pos(cx, dvec2(0.0, 0.0));
        }
        self.preview.link = Some(link);
        self.show_preview(cx);
    }

    /// Read the PDF of a row in the preview pane: the file the attachment
    /// cache keeps at once, else once the worker has fetched it.
    fn preview_attachment(&mut self, cx: &mut Cx, link: BookkeepingLink) {
        if self.preview.email.as_ref().is_some_and(|email| email.msg_key != link.msg_key) {
            self.preview.email = None;
        }
        let cache = self.ctx.as_ref().map(|ctx| ctx.attachment_cache.clone()).unwrap_or_default();
        let (msg_key, attachment_id, name, local) = (link.msg_key.clone(), link.attachment_id.clone(), link.attachment_name.clone(), link.local_pdf_path.clone());
        self.preview.link = Some(link);
        match cached_pdf(&local, &cache) {
            Some(path) => self.open_pdf(cx, path, &name),
            None => self.request_pdf(cx, msg_key, attachment_id, &name),
        }
    }

    fn request_pdf(&mut self, cx: &mut Cx, msg_key: String, attachment_id: String, name: &str) {
        self.pdf.close();
        self.preview.mode = PreviewMode::Pdf;
        self.preview.pdf_wait = None;
        self.pdf.name = name.to_owned();
        if msg_key.is_empty() {
            self.preview.pdf_note = "The file of this row is no longer on this computer, and the row has no email to fetch it from.".to_owned();
        } else if let Some(id) = self.next_id() {
            self.preview.pdf_wait = Some(id);
            self.preview.pdf_note = if name.is_empty() { "Opening the attachment…".to_owned() } else { format!("Opening {name}…") };
            self.outbox.push_back(IoRequest::FetchPdfAttachment { id, msg_key, attachment_id });
        }
        self.show_preview(cx);
    }

    /// Show a PDF in the pane. Its pages are parsed on the pool and arrive through `poll_pdf`.
    fn open_pdf(&mut self, cx: &mut Cx, path: PathBuf, name: &str) {
        let name = Some(name).filter(|name| !name.is_empty()).map(str::to_owned).unwrap_or_else(|| file_name(&path));
        self.pdf.open(cx, path, &name);
        self.pdf_first = 0;
        (self.preview.mode, self.preview.pdf_wait) = (PreviewMode::Pdf, None);
        self.preview.pdf_note.clear();
        let viewer = self.view.widget(cx, ids!(pdf_viewer));
        viewer.as_pdf_view().begin_load(cx, 0);
        viewer.portal_list(cx, ids!(list)).set_first_id_and_scroll(0, 0.0);
        self.show_preview(cx);
    }

    fn pdf_first_visible(&mut self, cx: &mut Cx) -> usize {
        self.view.widget(cx, ids!(pdf_viewer)).portal_list(cx, ids!(list)).first_id()
    }

    /// The pages the pool has parsed since the last look.
    fn poll_pdf(&mut self, cx: &mut Cx) {
        let events = self.pdf.poll();
        if events.is_empty() {
            return;
        }
        let viewer = self.view.widget(cx, ids!(pdf_viewer)).as_pdf_view();
        for event in events {
            match event {
                PdfLoadEvent::Opened { page_count } => viewer.begin_load(cx, page_count),
                PdfLoadEvent::Pages(pages) => viewer.append_pages(cx, pages),
                PdfLoadEvent::Done | PdfLoadEvent::Failed(_) => {}
            }
        }
        self.show_pdf(cx);
    }

    /// Back to Email: the message the PDF came with.
    fn pdf_back(&mut self, cx: &mut Cx) {
        match self.preview.link.clone() {
            Some(link) if !link.msg_key.is_empty() => self.preview_email(cx, link),
            _ => {
                self.pdf.close();
                (self.preview.mode, self.preview.pdf_wait) = (PreviewMode::Empty, None);
                self.show_preview(cx);
            }
        }
    }

    /// The PDF pane's bar and zoom for the document as it is now.
    fn show_pdf(&mut self, cx: &mut Cx) {
        if self.preview.mode != PreviewMode::Pdf {
            return;
        }
        self.pdf_first = self.pdf_first_visible(cx);
        let zoom = self.pdf.zoom_for(self.sidebar_w.max(SIDEBAR_W * 0.5));
        self.view.widget(cx, ids!(pdf_viewer)).as_pdf_view().set_zoom(cx, zoom);
        self.view.label(cx, ids!(pdf_name)).set_text(cx, &self.pdf.name);
        let pages = self.pdf.page_label(self.pdf_first);
        let pages = if pages.is_empty() { String::new() } else { format!("{pages} · {:.0}%", zoom * 100.0) };
        self.view.label(cx, ids!(pdf_pages)).set_text(cx, &pages);
        let status = match &self.pdf.error {
            Some(error) => error.clone(),
            None if !self.preview.pdf_note.is_empty() => self.preview.pdf_note.clone(),
            None if self.pdf.path.is_some() && self.pdf.page_count == 0 && !self.pdf.done => "Opening the PDF…".to_owned(),
            None => String::new(),
        };
        self.view.widget(cx, ids!(pdf_status)).set_visible(cx, !status.is_empty());
        self.view.label(cx, ids!(pdf_status)).set_text(cx, &status);
        self.view.widget(cx, ids!(pdf_viewer)).set_visible(cx, self.pdf.error.is_none() && self.pdf.path.is_some());
        self.view.widget(cx, ids!(pdf_back)).set_visible(cx, self.preview.link.as_ref().is_some_and(|link| !link.msg_key.is_empty()));
        self.view.redraw(cx);
    }

    /// The preview pane for what it holds: nothing, an email, or a PDF.
    fn show_preview(&mut self, cx: &mut Cx) {
        let mode = self.preview.mode;
        self.view.widget(cx, ids!(preview_empty)).set_visible(cx, mode == PreviewMode::Empty);
        self.view.widget(cx, ids!(email_pane)).set_visible(cx, mode == PreviewMode::Email);
        self.view.widget(cx, ids!(pdf_pane)).set_visible(cx, mode == PreviewMode::Pdf);
        self.view.label(cx, ids!(email_place)).set_text(cx, &self.preview.place);
        match mode {
            PreviewMode::Empty => {}
            PreviewMode::Pdf => self.show_pdf(cx),
            PreviewMode::Email => self.show_email(cx),
        }
        self.view.redraw(cx);
    }

    /// The email of the preview: what the mail said, as passive content.
    fn show_email(&mut self, cx: &mut Cx) {
        let subject = self.preview.link.as_ref().map(|link| link.email_subject.clone()).unwrap_or_default();
        let (subject, from, to, date, body, attachments) = match &self.preview.email {
            Some(email) => {
                let body = if email.presentation.is_empty() { crate::presentation::plain(&email.body_text) } else { email.presentation.clone() };
                let date = if email.date_unix == 0 { String::new() } else { crate::model::format_reader_date(email.date_unix) };
                (email.subject.clone(), email.from.clone(), format!("To: {}", email.to), date, body, email.attachments.clone())
            }
            None if !self.preview.email_error.is_empty() => (subject, String::new(), String::new(), String::new(), String::new(), Vec::new()),
            None => (subject, String::new(), String::new(), String::new(), crate::presentation::plain("Loading message…"), Vec::new()),
        };
        for (path, text) in [(ids!(email_subject), &subject), (ids!(email_from), &from), (ids!(email_to), &to), (ids!(email_date), &date)] {
            self.view.label(cx, path).set_text(cx, text);
            self.view.widget(cx, path).set_visible(cx, !text.is_empty());
        }
        self.view.html(cx, ids!(email_body)).set_text(cx, &body);
        self.view.widget(cx, ids!(email_attachments)).set_visible(cx, !attachments.is_empty());
        for (index, path) in ATTACHMENT_PATHS.iter().enumerate() {
            let row = self.view.button(cx, path);
            row.set_visible(cx, index < attachments.len());
            if let Some(att) = attachments.get(index) {
                let size = size_label(att.size_bytes);
                row.set_text(cx, &if size.is_empty() { att.name.clone() } else { format!("{} · {size}", att.name) });
            }
        }
        let more = attachments.len().saturating_sub(ATTACHMENT_ROWS);
        self.view.widget(cx, ids!(att_more)).set_visible(cx, more > 0);
        self.view.label(cx, ids!(att_more)).set_text(cx, &format!("and {more} more: open the message in Mail"));
        self.view.widget(cx, ids!(email_status)).set_visible(cx, !self.preview.email_error.is_empty());
        self.view.label(cx, ids!(email_status)).set_text(cx, &self.preview.email_error);
        self.view.button(cx, ids!(open_in_mail)).set_enabled(cx, self.preview.link.as_ref().is_some_and(|link| !link.msg_key.is_empty()));
    }

    /// A press on one of the email's attachments.
    fn attachment_clicked(&mut self, cx: &mut Cx, index: usize) {
        let Some((msg_key, att)) = self.preview.email.as_ref().and_then(|email| Some((email.msg_key.clone(), email.attachments.get(index)?.clone()))) else { return };
        if !att.is_pdf {
            self.preview.email_error = format!("{} is not a PDF: open the message in Mail to see it.", att.name);
            return self.show_preview(cx);
        }
        match att.local_pdf_path.filter(|path| AttachmentCache::is_kept_file(path)) {
            Some(path) => self.open_pdf(cx, path, &att.name),
            None => self.request_pdf(cx, msg_key, att.id, &att.name),
        }
    }
}

const ATTACHMENT_PATHS: [&[LiveId]; ATTACHMENT_ROWS] = [ids!(att0), ids!(att1), ids!(att2), ids!(att3), ids!(att4), ids!(att5), ids!(att6), ids!(att7)];

// What arrives and what is pressed.
impl BookkeepingView {
    /// A reply of the worker to a request of the window's own.
    fn on_io(&mut self, cx: &mut Cx, reply: IoReply) {
        // The workbook is the assistant's while it works: what would write it waits for the turn's end.
        if self.is_busy() && matches!(reply, IoReply::Statement { .. } | IoReply::Workbook { .. }) {
            return self.deferred.push(reply);
        }
        match reply {
            IoReply::Tool { .. } => {}
            IoReply::Statement { id, path, result } => {
                self.awaited.statements.retain(|(waiting, _)| *waiting != id);
                self.statement_read(cx, &path, result);
                self.show_busy(cx);
            }
            IoReply::Workbook { id, path, upgrade: true, result } => {
                if self.awaited.open != Some(id) {
                    return;
                }
                self.awaited.open = None;
                match result {
                    Ok(loaded) => {
                        // Edits of the workbook that goes are written to its own file first.
                        self.save_now(cx);
                        let year = loaded.fiscal_year.unwrap_or(self.year);
                        self.show_workbook(cx, loaded.workbook.into_workbook(), path, year);
                        self.set_status(cx, "", false);
                    }
                    Err(error) => self.set_status(cx, &error, true),
                }
            }
            IoReply::Workbook { id, path, upgrade: false, result } => {
                let Some(at) = self.awaited.invoices.iter().position(|(waiting, _)| *waiting == id) else { return };
                let (_, kind) = self.awaited.invoices.remove(at);
                self.invoices_read(cx, &path, kind, result);
            }
            IoReply::Saved { id, path, result } => {
                if self.saving == Some(id) {
                    self.saving = None;
                }
                if let Err(error) = result {
                    // The edits are still owed to the file: the next change or Save tries again.
                    self.dirty = true;
                    self.set_status(cx, &format!("{} could not be saved: {error}", file_name(&path)), true);
                }
                self.show_file(cx);
            }
            IoReply::EmailPreview { id, result, .. } => {
                if self.preview.email_wait != Some(id) {
                    return;
                }
                self.preview.email_wait = None;
                match result {
                    Ok((email, seen)) => {
                        // The person read it here: the assistant may link it from now on.
                        if let Some(controller) = self.controller.as_mut() {
                            controller.note_seen_mail(seen);
                        }
                        self.preview.email = Some(email);
                    }
                    Err(error) => self.preview.email_error = error,
                }
                self.show_preview(cx);
            }
            IoReply::PdfAttachment { id, result, .. } => {
                if self.preview.pdf_wait != Some(id) {
                    return;
                }
                self.preview.pdf_wait = None;
                match result {
                    Ok((path, name, seen)) => {
                        if let Some(controller) = self.controller.as_mut() {
                            controller.note_seen_mail(seen);
                        }
                        self.open_pdf(cx, path, &name);
                    }
                    Err(error) => {
                        self.preview.pdf_note = error;
                        self.show_preview(cx);
                    }
                }
            }
        }
    }

    /// Take what the worker, the model and the PDF loader sent, and write
    /// the edits whose pause is over. Nothing here waits.
    fn poll(&mut self, cx: &mut Cx) {
        self.flush_outbox(cx);
        let sheets = self.sheets(cx);
        let events = match (self.controller.as_mut(), sheets.workbook_mut()) {
            (Some(controller), Some(mut wb)) => controller.poll(&mut wb),
            _ => return,
        };
        for event in events {
            self.on_turn_event(cx, event);
        }
        for reply in if self.is_busy() { Vec::new() } else { std::mem::take(&mut self.deferred) } {
            self.on_io(cx, reply);
        }
        self.poll_pdf(cx);
        if self.save_at.is_some_and(|at| Instant::now() >= at) && !self.is_busy() {
            self.save_now(cx);
        }
        self.flush_outbox(cx);
    }

    fn actions(&mut self, cx: &mut Cx, actions: &Actions) {
        for action in actions {
            if let Some(answer) = action.downcast_ref::<FileDialogAction>() {
                self.dialog_answer(cx, answer);
            }
        }
        let busy = self.is_busy();
        for action in self.sheets(cx).actions(actions) {
            match action {
                MpSheetsAction::CellClicked { sheet, pos, .. } => self.cell_clicked(cx, &sheet, pos),
                // The person's own edit: it is the last undo step now, not the assistant's.
                MpSheetsAction::WorkbookModified => {
                    self.ai_undo_steps = 0;
                    self.mark_dirty(cx);
                    self.show_pill(cx);
                    self.show_assistant(cx);
                }
                MpSheetsAction::None => {}
            }
        }
        let clicked = |view: &mut Self, cx: &mut Cx, path: &[LiveId]| view.view.button(cx, path).clicked(actions);

        // The toolbar. What writes the workbook waits while the assistant has it.
        if !busy {
            if clicked(self, cx, ids!(bk_new)) {
                self.new_workbook(cx);
            }
            if clicked(self, cx, ids!(bk_open)) {
                let dir = self.ctx.as_ref().map(|ctx| ctx.bookkeeping_dir.clone());
                self.open_dialog(cx, DIALOG_OPEN, "Open a Bookkeeping Workbook", dir, ("Excel workbook", &["xlsx"]), false);
            }
            if clicked(self, cx, ids!(bk_import)) {
                self.open_dialog(cx, DIALOG_STATEMENT, "Import Bank Statements", None, ("Bank statement (CAMT.053, MT940, CSV, PDF)", &["xml", "sta", "940", "mt940", "swi", "csv", "txt", "tsv", "pdf"]), true);
            }
            if clicked(self, cx, ids!(bk_link)) {
                self.open_link_modal(cx);
            }
            if clicked(self, cx, ids!(bk_auto_match)) {
                self.auto_match(cx);
            }
            if let Some(year) = self.view.drop_down(cx, ids!(bk_year)).changed(actions).and_then(|index| self.years.get(index).copied()) {
                self.set_year(cx, year);
            }
        }
        let quarters: [(&[LiveId], Option<u8>); 5] = [(ids!(bk_q1), Some(1)), (ids!(bk_q2), Some(2)), (ids!(bk_q3), Some(3)), (ids!(bk_q4), Some(4)), (ids!(bk_whole_year), None)];
        for (path, quarter) in quarters {
            if self.choice_clicked(cx, path, actions) {
                self.set_quarter(cx, quarter);
            }
        }
        if clicked(self, cx, ids!(bk_save)) && !busy {
            // Save writes the file also when nothing changed: a new workbook gets its file.
            self.dirty = true;
            self.save_now(cx);
        }
        if clicked(self, cx, ids!(bk_reveal)) {
            self.reveal(cx);
        }
        if clicked(self, cx, ids!(bk_ai_pane)) {
            self.sidebar_open = !self.sidebar_open;
            self.show_side(cx);
        }
        if clicked(self, cx, ids!(working_stop)) || clicked(self, cx, ids!(bk_stop)) {
            if let Some(controller) = self.controller.as_mut() {
                controller.cancel();
                controller.cancel_statement();
            }
        }

        // The dialog that links an invoice spreadsheet.
        if self.view.modal(cx, ids!(link_modal)).dismissed(actions) || clicked(self, cx, ids!(link_cancel)) || clicked(self, cx, ids!(link_cancel_x)) {
            self.view.modal(cx, ids!(link_modal)).close(cx);
        }
        for (path, sales) in [(ids!(link_expenses), false), (ids!(link_sales), true)] {
            if self.choice_clicked(cx, path, actions) {
                self.link_sales = sales;
                self.show_link_target(cx);
            }
        }
        if clicked(self, cx, ids!(link_browse)) {
            let dir = self.ctx.as_ref().map(|ctx| ctx.mailboxes_dir.clone());
            self.open_dialog(cx, DIALOG_INVOICES, "Link Invoice Sheets", dir, ("Excel workbook", &["xlsx"]), true);
        }
        let picked = self.view.portal_list(cx, ids!(link_files)).items_with_actions(actions).into_iter().find_map(|(index, item)| item.button(cx, ids!(pick)).clicked(actions).then_some(index));
        if let Some(path) = picked.and_then(|index| self.link_files.get(index).cloned()) {
            self.view.modal(cx, ids!(link_modal)).close(cx);
            self.link_invoices(cx, path);
        }

        // The sidebar.
        for (path, tab) in [(ids!(tab_ai), SideTab::Assistant), (ids!(tab_preview), SideTab::Preview)] {
            if self.choice_clicked(cx, path, actions) {
                self.show_side_tab(cx, tab);
            }
        }
        let typed = self.view.text_input(cx, ids!(chat_input)).returned(actions).map(|(text, _)| text);
        let typed = typed.or_else(|| clicked(self, cx, ids!(bk_send)).then(|| self.view.text_input(cx, ids!(chat_input)).text()));
        if let Some(text) = typed {
            self.send_chat(cx, &text);
        }
        let period = self.period_label();
        let asks: [(&[LiveId], String); 3] = [
            (ids!(chip_find_missing), format!("Find the missing invoices of {period}: for each bank row marked Missing Invoice, search my mail for its invoice, read it and link it.")),
            (ids!(chip_review_diffs), format!("Review the bank rows of {period} that are marked Needs Review: say what differs for each, and fix what is certain.")),
            (ids!(chip_check_vat), format!("Check the VAT of {period}: give the summary, and name every row that would make the return wrong.")),
        ];
        for (path, ask) in asks {
            if clicked(self, cx, path) {
                self.send_chat(cx, &ask);
            }
        }
        if clicked(self, cx, ids!(chip_undo_ai)) {
            self.undo_ai(cx);
        }
        if clicked(self, cx, ids!(bk_new_chat)) {
            self.new_chat(cx);
        }
        if clicked(self, cx, ids!(bk_compact)) {
            self.compact_and_continue(cx);
        }
        let toggled = self.view.portal_list(cx, ids!(chat)).items_with_actions(actions).into_iter().find_map(|(index, item)| item.button(cx, ids!(toggle)).clicked(actions).then_some(index));
        if let Some(ChatItem::Tools { open, .. }) = toggled.and_then(|index| self.chat.get_mut(index)) {
            *open = !*open;
            self.view.redraw(cx);
        }

        // The preview.
        if clicked(self, cx, ids!(open_in_mail)) {
            if let Some(msg_key) = self.preview.link.as_ref().map(|link| link.msg_key.clone()).filter(|key| !key.is_empty()) {
                cx.widget_action(self.widget_uid(), BookkeepingAction::OpenEmailInMainWindow { msg_key });
            }
        }
        for (index, path) in ATTACHMENT_PATHS.iter().enumerate() {
            if clicked(self, cx, path) {
                self.attachment_clicked(cx, index);
            }
        }
        if clicked(self, cx, ids!(pdf_back)) {
            self.pdf_back(cx);
        }
        let pane = self.sidebar_w.max(SIDEBAR_W * 0.5);
        for (path, steps) in [(ids!(pdf_zoom_in), 1), (ids!(pdf_zoom_out), -1)] {
            if clicked(self, cx, path) {
                self.pdf.step_zoom(steps, pane);
                self.show_pdf(cx);
            }
        }
        if clicked(self, cx, ids!(pdf_zoom_reset)) {
            self.pdf.set_actual_size();
            self.show_pdf(cx);
        }
        if clicked(self, cx, ids!(pdf_open)) {
            if let Some(path) = self.pdf.path.clone() {
                open_attachment(cx, &path);
            }
        }
        self.show_busy(cx);
    }
}

impl Widget for BookkeepingView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // The pause after the last edit is over.
        if self.save_timer.is_event(event).is_some() {
            self.save_at = self.save_at.map(|at| at.min(Instant::now()));
        }
        // The worker, the model and the PDF loader wake the UI with a signal.
        if matches!(event, Event::Signal | Event::Timer(_) | Event::Actions(_)) {
            self.poll(cx);
        }
        self.view.handle_event(cx, event, scope);
        if let Event::Actions(actions) = event {
            self.actions(cx, actions);
            self.flush_outbox(cx);
        }
        // The page the PDF pane names follows its scrolling.
        if self.preview.mode == PreviewMode::Pdf && self.pdf.path.is_some() && self.pdf_first_visible(cx) != self.pdf_first {
            self.show_pdf(cx);
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let width = cx.turtle().inner_size().x;
        if width.is_finite() && width > 0.0 && width != self.width {
            self.width = width;
            self.layout(cx);
            if self.preview.mode == PreviewMode::Pdf {
                self.show_pdf(cx);
            }
        }
        let chat_uid = self.view.portal_list(cx, ids!(chat)).widget_uid();
        let files_uid = self.view.portal_list(cx, ids!(link_files)).widget_uid();
        while let Some(step) = self.view.draw_walk(cx, scope, walk).step() {
            let uid = step.widget_uid();
            let list = step.as_portal_list();
            let Some(mut list) = list.borrow_mut() else { continue };
            if uid == chat_uid {
                list.set_item_range(cx, 0, self.chat.len());
                while let Some(index) = list.next_visible_item(cx) {
                    let Some(entry) = self.chat.get(index) else { continue };
                    let item = match entry {
                        ChatItem::User(text) | ChatItem::Assistant(text) | ChatItem::Note(text) => {
                            let template = match entry {
                                ChatItem::User(_) => live_id!(User),
                                ChatItem::Assistant(_) => live_id!(Assistant),
                                _ => live_id!(Note),
                            };
                            let item = list.item(cx, index, template);
                            item.label(cx, ids!(text)).set_text(cx, text);
                            item
                        }
                        ChatItem::Tools { calls, open } => {
                            let item = list.item(cx, index, live_id!(Tools));
                            item.button(cx, ids!(toggle)).set_text(cx, &tools_heading(calls, *open));
                            item.widget(cx, ids!(detail)).set_visible(cx, *open);
                            item.label(cx, ids!(detail)).set_text(cx, &calls.iter().map(ToolCall::line).collect::<Vec<_>>().join("\n"));
                            item
                        }
                    };
                    item.draw_all(cx, &mut Scope::empty());
                }
            } else if uid == files_uid {
                list.set_item_range(cx, 0, self.link_files.len());
                while let Some(index) = list.next_visible_item(cx) {
                    let Some(path) = self.link_files.get(index) else { continue };
                    let item = list.item(cx, index, live_id!(File));
                    item.button(cx, ids!(pick)).set_text(cx, &file_name(path));
                    item.draw_all(cx, &mut Scope::empty());
                }
            }
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_scanner::engine::testkit::{invoice_mail, MockMail};
    use crate::bookkeeping::{
        agent::{BookkeepingAgentEvent, MockBookkeepingAgent},
        io_worker::tests::ScriptedStatementModel,
        workbook::{apply_edits, bank_rows, link_edits, next_link_row, open_or_upgrade_bookkeeping_workbook, SHEET_LINKS, SHEET_VAT},
    };
    use crate::gmail::testutil::TempDir;
    use makepad_app_module::AppModule;

    const WINDOW: Vec2d = Vec2d { x: 1520.0, y: 920.0 };

    /// The widget as the window creates it, under one of the macOS sheets or (`None`) the plain theme.
    fn root(dark: Option<bool>) -> (Cx, WidgetRef) {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let root = cx.with_vm(|vm| {
            if let Some(dark) = dark {
                desktop_style::install(vm, desktop_style::StyleSheet::load(desktop_style::DesktopStyle::Macos.sheet(dark)));
            }
            makepad_widgets::script_mod(vm);
            // The sheets theme, the sheets view and Mail's own widgets, this one among them.
            crate::script_mod(vm);
            let value = script_eval!(vm, {use mod.widgets.* BookkeepingView{}});
            let root = WidgetRef::script_from_value(vm, value);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "dark {dark:?}: {errors:?}");
            root
        });
        (cx, root)
    }

    fn context(dir: &TempDir) -> BookkeepingContext {
        BookkeepingContext {
            account_email: "books@example.test".into(),
            gmail_client: None,
            mailboxes_dir: dir.path().join("mailboxes"),
            bookkeeping_dir: dir.path().join("bookkeeping"),
            attachment_cache: dir.path().join("attachments"),
            scan_db: dir.path().join("ai-scan.sqlite3"),
            mail_db: dir.path().join("mail.sqlite3"),
        }
    }

    /// Open the books of `dir` with a scripted assistant and `mail` as the mailbox.
    fn open(view: &mut BookkeepingView, cx: &mut Cx, dir: &TempDir, mail: Option<MockMail>, script: Vec<Vec<BookkeepingAgentEvent>>) {
        let deps = IoDeps {
            mail: mail.map(|mail| Arc::new(mail) as Arc<dyn crate::ai_scanner::engine::ScanMailSource>),
            cache: None,
            attachments: AttachmentCache::at_dir(dir.path().join("attachments")),
            statement_model: Box::new(ScriptedStatementModel::default()),
        };
        view.install(cx, context(dir), Box::new(MockBookkeepingAgent::new(script)), deps);
    }

    fn click(view: &mut BookkeepingView, cx: &mut Cx, path: &[LiveId]) -> ActionsBuf {
        let button = view.view.button(cx, path);
        let click = cx.capture_actions(|cx| cx.widget_action(button.widget_uid(), ButtonAction::Clicked(KeyModifiers::default())));
        cx.capture_actions(|cx| view.actions(cx, &click))
    }

    /// What the spreadsheet widget reports, as the view hears it.
    fn cell_click(view: &mut BookkeepingView, cx: &mut Cx, sheet: &str, pos: (usize, usize)) {
        let uid = view.sheets(cx).widget_uid();
        let actions = cx.capture_actions(|cx| cx.widget_action(uid, MpSheetsAction::CellClicked { sheet: sheet.to_owned(), pos, hyperlink: None }));
        view.actions(cx, &actions);
    }

    /// Take what the other threads send until `done`.
    fn pump(view: &mut BookkeepingView, cx: &mut Cx, what: &str, mut done: impl FnMut(&BookkeepingView) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(view) {
            assert!(Instant::now() < deadline, "{what} never happened (status: {})", view.status);
            std::thread::sleep(Duration::from_millis(1));
            view.poll(cx);
        }
    }

    /// One frame of the widget on a pass of its own.
    fn draw(cx: &mut Cx, view: &mut BookkeepingView) {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let pass = DrawPass::new(cx);
        pass.set_size(cx, WINDOW);
        let mut list = DrawList2d::new(cx);
        let overlay = Overlay { draw_list: DrawList::new(cx) };
        cx.redraw_all();
        let event = std::mem::take(&mut cx.new_draw_event);
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, Some(1.0));
        list.begin_always(&mut cx2d);
        overlay.begin(&mut cx2d);
        cx2d.begin_root_turtle(WINDOW, Layout::flow_overlay());
        assert!(view.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fill()).is_ok());
        cx2d.end_pass_sized_turtle();
        overlay.end(&mut cx2d);
        list.end(&mut cx2d);
        cx2d.end_pass(&pass);
    }

    fn text(view: &mut BookkeepingView, cx: &mut Cx, path: &[LiveId]) -> String {
        view.view.widget(cx, path).text()
    }

    fn shown(view: &mut BookkeepingView, cx: &mut Cx, path: &[LiveId]) -> bool {
        view.view.widget(cx, path).visible()
    }

    #[test]
    fn evaluates_cleanly_in_fresh_vm_and_preserves_mail_module() {
        for dark in [None, Some(false), Some(true)] {
            let dir = TempDir::new("bookkeeping-window");
            let (mut cx, root) = root(dark);
            let mut view = root.borrow_mut::<BookkeepingView>().unwrap();
            let answer = vec![BookkeepingAgentEvent::Delta("All rows are settled.".into()), BookkeepingAgentEvent::TurnDone { tool_calls: 0, route_label: "qwen3.8 · this computer".into() }];
            open(&mut view, &mut cx, &dir, None, vec![answer]);
            draw(&mut cx, &mut view);
            let errors = cx.with_vm(|vm| vm.take_errors());
            assert!(errors.is_empty(), "dark {dark:?}: the first frame raised {errors:?}");

            // The four sheets of the books are the tabs; the hidden one is not among them.
            let sheets = view.sheets(&mut cx);
            let tabs: [&[LiveId]; 4] = [ids!(tab0), ids!(tab1), ids!(tab2), ids!(tab3)];
            assert_eq!(tabs.map(|tab| sheets.widget(&mut cx, tab).text()), [SHEET_BANK, SHEET_SALES, SHEET_EXPENSES, SHEET_VAT], "dark {dark:?}");
            assert!(!sheets.widget(&mut cx, ids!(tab4)).visible() && !sheets.select_sheet_by_name(&mut cx, SHEET_LINKS), "dark {dark:?}: the links sheet has no tab");
            assert!(sheets.workbook().is_some_and(|wb| wb.sheets.len() == 5 && wb.sheets.iter().filter(|sheet| sheet.hidden).count() == 1));

            // The toolbar, the pill and the assistant's pane are there; the preview is behind its tab.
            assert_eq!(text(&mut view, &mut cx, ids!(audit_pill)), "Matched 0/0 · 0 Needs Review · 0 Missing Invoices", "dark {dark:?}");
            for path in [ids!(bk_new), ids!(bk_open), ids!(bk_import), ids!(bk_link), ids!(bk_year), ids!(bk_auto_match), ids!(bk_save), ids!(bk_reveal), ids!(bk_ai_pane), ids!(chat_input), ids!(bk_send)] {
                assert!(!view.view.widget(&mut cx, path).is_empty(), "dark {dark:?}: {path:?} is missing");
            }
            assert!(shown(&mut view, &mut cx, ids!(sidebar)) && shown(&mut view, &mut cx, ids!(ai_pane)) && !shown(&mut view, &mut cx, ids!(preview_pane)), "dark {dark:?}");
            click(&mut view, &mut cx, ids!(bk_ai_pane));
            assert!(!shown(&mut view, &mut cx, ids!(sidebar)), "dark {dark:?}: the pane folds away");
            click(&mut view, &mut cx, ids!(bk_ai_pane));
            assert!(shown(&mut view, &mut cx, ids!(sidebar)));

            // While Qwen works the sheet is read-only and Stop shows; after its answer it is the person's again.
            view.send_chat(&mut cx, "is everything matched?");
            assert!(view.is_busy() && view.was_busy && shown(&mut view, &mut cx, ids!(working)), "dark {dark:?}: Qwen has the sheet");
            assert_eq!(text(&mut view, &mut cx, ids!(working_text)), "Qwen working… the sheet is read-only");
            pump(&mut view, &mut cx, "Qwen's answer", |view| !view.is_busy());
            assert!(!view.was_busy && !shown(&mut view, &mut cx, ids!(working)));
            assert_eq!(view.chat, [ChatItem::User("is everything matched?".into()), ChatItem::Assistant("All rows are settled.".into())]);
            draw(&mut cx, &mut view);
            view.shutdown(&mut cx);
            drop(view);

            // Mail as a module still mints its own root in a fresh isolate: the window's widgets ride along unseen.
            let vm_id = cx.alloc_splash_vm_with_grants(HostGrants::LOCAL_RESOURCES, None);
            cx.with_script_vm_id(vm_id, |vm| {
                crate::MAIL_MODULE.register(vm);
                let value = script_eval!(vm, {use mod.widgets.* MailView{}});
                let module_root = WidgetRef::script_from_value(vm, value);
                let errors = vm.take_errors();
                assert!(errors.is_empty() && module_root.borrow::<crate::MailView>().is_some(), "dark {dark:?}: the module's isolate raised {errors:?}");
            });
            cx.free_splash_vm(vm_id);
        }
    }

    #[test]
    fn cell_click_resolves_email_and_pdf_preview_and_open_in_mail_action() {
        let dir = TempDir::new("bookkeeping-preview");
        let (mut cx, root) = root(None);
        let mut view = root.borrow_mut::<BookkeepingView>().unwrap();
        open(&mut view, &mut cx, &dir, Some(MockMail::new(vec![invoice_mail("m-inv", "2023-03-10", "CloudHost BV", "INV-1", "100.00", "21.00", "121.00")])), Vec::new());

        // Books with an expense whose email and attachment are on record.
        let mut wb = new_bookkeeping_workbook(2023, "EUR", "books@example.test");
        let (links, row) = (wb.sheet_index(SHEET_LINKS).unwrap(), next_link_row(&wb));
        let link = BookkeepingLink {
            sheet_name: SHEET_EXPENSES.into(),
            row_1based: 2,
            msg_key: "m-inv".into(),
            thread_id: "thread-m-inv".into(),
            attachment_id: "att-0".into(),
            attachment_name: "INV-1.pdf".into(),
            email_subject: "Invoice INV-1".into(),
            ..Default::default()
        };
        apply_edits(&mut wb, link_edits(links, row, &link));
        view.show_workbook(&mut cx, wb, dir.path().join("bookkeeping").join("books.xlsx"), 2023);
        draw(&mut cx, &mut view);

        // A cell that links nothing leaves the sidebar alone.
        cell_click(&mut view, &mut cx, SHEET_EXPENSES, (1, invoice_col::PARTY));
        cell_click(&mut view, &mut cx, SHEET_EXPENSES, (0, invoice_col::EMAIL));
        cell_click(&mut view, &mut cx, SHEET_EXPENSES, (5, invoice_col::EMAIL));
        assert!(view.side_tab == SideTab::Assistant && view.outbox.is_empty() && view.preview.mode == PreviewMode::Empty);

        // The Attachment cell: the sidebar turns to the preview and the PDF is fetched and read there.
        cell_click(&mut view, &mut cx, SHEET_EXPENSES, (1, invoice_col::ATTACHMENT));
        assert!(matches!(view.outbox.back(), Some(IoRequest::FetchPdfAttachment { msg_key, attachment_id, .. }) if msg_key == "m-inv" && attachment_id == "att-0"), "the attachment is asked of the worker");
        assert!(view.side_tab == SideTab::Preview && shown(&mut view, &mut cx, ids!(preview_pane)) && shown(&mut view, &mut cx, ids!(pdf_pane)) && !shown(&mut view, &mut cx, ids!(ai_pane)));
        assert_eq!(text(&mut view, &mut cx, ids!(pdf_status)), "Opening INV-1.pdf…");
        pump(&mut view, &mut cx, "the fetched PDF", |view| view.pdf.done);
        assert!(view.pdf.error.is_none() && view.pdf.page_count == 1 && view.pdf.path.as_ref().is_some_and(|path| path.starts_with(dir.path().join("attachments"))), "the PDF is the cache's own file");
        assert!(shown(&mut view, &mut cx, ids!(pdf_viewer)) && !shown(&mut view, &mut cx, ids!(pdf_status)) && text(&mut view, &mut cx, ids!(pdf_name)) == "INV-1.pdf");
        draw(&mut cx, &mut view);

        // The Email cell: the message is fetched and shown as passive content, with its attachment.
        cell_click(&mut view, &mut cx, SHEET_EXPENSES, (1, invoice_col::EMAIL));
        assert!(matches!(view.outbox.back(), Some(IoRequest::FetchEmailPreview { msg_key, .. }) if msg_key == "m-inv"), "the email is asked of the worker");
        assert!(shown(&mut view, &mut cx, ids!(email_pane)) && !shown(&mut view, &mut cx, ids!(pdf_pane)) && view.pdf.path.is_none());
        pump(&mut view, &mut cx, "the email", |view| view.preview.email.is_some());
        assert_eq!([ids!(email_subject), ids!(email_place), ids!(att0)].map(|path| text(&mut view, &mut cx, path)), ["Invoice INV-1", "Money Out (Expenses) · row 2", &format!("INV-1.pdf · {}", size_label(view.preview.email.as_ref().unwrap().attachments[0].size_bytes))]);
        assert!(shown(&mut view, &mut cx, ids!(email_attachments)) && shown(&mut view, &mut cx, ids!(att0)) && !shown(&mut view, &mut cx, ids!(att1)) && !shown(&mut view, &mut cx, ids!(email_status)));
        draw(&mut cx, &mut view);

        // Its attachment button reads the PDF the cache now keeps, with no second fetch.
        click(&mut view, &mut cx, ids!(att0));
        assert!(view.outbox.is_empty() && view.preview.mode == PreviewMode::Pdf && view.pdf.path.is_some(), "the kept file opens at once");
        click(&mut view, &mut cx, ids!(pdf_back));
        assert!(view.preview.mode == PreviewMode::Email && view.outbox.is_empty() && shown(&mut view, &mut cx, ids!(email_pane)), "back to the email that is already read");

        // Open in Mail asks the window for the main one.
        let emitted = click(&mut view, &mut cx, ids!(open_in_mail));
        let asked: Vec<BookkeepingAction> = emitted.filter_widget_actions_cast::<BookkeepingAction>(view.widget_uid()).collect();
        assert_eq!(asked, [BookkeepingAction::OpenEmailInMainWindow { msg_key: "m-inv".into() }]);
        view.shutdown(&mut cx);
    }

    #[test]
    fn file_dialog_routing_imports_statements_and_updates_audit_pill() {
        let dir = TempDir::new("bookkeeping-import");
        let (mut cx, root) = root(None);
        let mut view = root.borrow_mut::<BookkeepingView>().unwrap();
        open(&mut view, &mut cx, &dir, None, Vec::new());
        let books = view.path.clone().unwrap();
        assert!(books.starts_with(dir.path().join("bookkeeping")) && !books.exists() && !view.dirty, "empty books have no file yet");

        let entry = |amount: &str, sign: &str, day: &str, party: &str, note: &str| {
            format!("<Ntry><Amt Ccy=\"EUR\">{amount}</Amt><CdtDbtInd>{sign}</CdtDbtInd><Sts>BOOK</Sts><BookgDt><Dt>{day}</Dt></BookgDt><NtryDtls><TxDtls><RltdPties><Cdtr><Nm>{party}</Nm></Cdtr><Dbtr><Nm>{party}</Nm></Dbtr></RltdPties><RmtInf><Ustrd>{note}</Ustrd></RmtInf></TxDtls></NtryDtls></Ntry>")
        };
        let statement = dir.path().join("statement-2023.xml");
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Document xmlns=\"urn:iso:std:iso:20022:tech:xsd:camt.053.001.02\"><BkToCstmrStmt><Stmt><Id>S1</Id><Acct><Id><IBAN>NL91ABNA0417164300</IBAN></Id><Ccy>EUR</Ccy></Acct>{}{}{}</Stmt></BkToCstmrStmt></Document>",
            entry("121.00", "DBIT", "2023-01-15", "CloudHost BV", "Order 5512"),
            entry("60.50", "DBIT", "2023-02-03", "Drukkerij Jansen", "Order 771"),
            entry("242.00", "CRDT", "2023-02-20", "Client Three", "Project work")
        );
        std::fs::write(&statement, xml).unwrap();

        // Another dialog's answer and a cancel are not this import's.
        let other = cx.capture_actions(|cx| {
            cx.action(FileDialogAction::FileSelected { id: live_id!(someone_elses), paths: vec![statement.clone()] });
            cx.action(FileDialogAction::FileCancelled { id: DIALOG_STATEMENT });
        });
        view.actions(&mut cx, &other);
        assert!(view.outbox.is_empty() && view.awaited.statements.is_empty());

        let chosen = cx.capture_actions(|cx| cx.action(FileDialogAction::FileSelected { id: live_id!(bk_import_statement), paths: vec![statement.clone()] }));
        view.actions(&mut cx, &chosen);
        assert!(matches!(view.outbox.back(), Some(IoRequest::ParseStatement { path, .. }) if *path == statement), "the statement is read by the worker");
        pump(&mut view, &mut cx, "the statement", |view| view.awaited.statements.is_empty());

        // Its rows are in the books, matched as far as that is certain, and the pill says so.
        let rows = view.sheets(&mut cx).workbook().map(|wb| bank_rows(&wb).into_iter().map(|row| (row.date, row.amount_cents, row.status)).collect::<Vec<_>>()).unwrap();
        let missing = || "Missing Invoice".to_owned();
        assert_eq!(rows, [("2023-01-15".to_owned(), -12_100, missing()), ("2023-02-03".to_owned(), -6_050, missing()), ("2023-02-20".to_owned(), 24_200, missing())]);
        assert_eq!(text(&mut view, &mut cx, ids!(audit_pill)), "Matched 0/3 · 0 Needs Review · 3 Missing Invoices");
        assert!(view.year == 2023 && shown(&mut view, &mut cx, ids!(pill_open)) && !shown(&mut view, &mut cx, ids!(pill_ready)), "empty books take the statement's year");
        assert_eq!(view.status, "statement-2023.xml: 3 added, 0 already here · 0 auto-matched, 0 to review, 3 missing an invoice");
        click(&mut view, &mut cx, ids!(bk_q1.pick));
        assert_eq!(text(&mut view, &mut cx, ids!(audit_pill)), "Matched 0/3 · 0 Needs Review · 3 Missing Invoices", "all three rows are of the first quarter");
        assert_eq!(text(&mut view, &mut cx, ids!(chip_check_vat)), "Check Q1 VAT");

        // The edit waits out its pause, then the worker writes the file whole.
        assert!(view.dirty && view.saving.is_none() && !books.exists() && view.save_at.is_some_and(|at| at > Instant::now() + SAVE_DEBOUNCE / 2), "the save waits for a pause in the editing");
        view.save_at = Some(Instant::now());
        pump(&mut view, &mut cx, "the save", |view| !view.dirty && view.saving.is_none());
        let kept: Vec<String> = std::fs::read_dir(books.parent().unwrap()).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(kept, [file_name(&books)], "the workbook and nothing beside it");
        let (saved, year) = open_or_upgrade_bookkeeping_workbook(&books).unwrap();
        assert!(year == 2023 && bank_rows(&saved).len() == 3 && text(&mut view, &mut cx, ids!(file)).ends_with(" · Saved"));

        // The same statement again adds nothing, and the last edits are on disk when the window goes.
        view.import_statement(&mut cx, statement.clone());
        pump(&mut view, &mut cx, "the statement again", |view| view.awaited.statements.is_empty());
        assert!(view.status.starts_with("statement-2023.xml: 0 added, 3 already here") && view.dirty);
        std::fs::remove_file(&books).unwrap();
        view.shutdown(&mut cx);
        assert!(view.controller.is_none() && !view.dirty && bank_rows(&open_or_upgrade_bookkeeping_workbook(&books).unwrap().0).len() == 3, "shutdown waits for the last save");
    }
}
