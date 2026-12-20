use super::{Attribute, Group, IppValue as Value, Message};
use crate::http;
use crate::transport::{Body, IppTransport, Progress};
use crate::{
    negotiate_format_for_ticket, write_document, ColorMode, MarkerSupply, Orientation, PageRange, PaperSize,
    PrintDocument, PrintError, PrintJobState, PrintJobStatus, PrintTicket,
    PrinterCapabilities, PrinterState, Result, ScaleMode,
};

pub const PRINT_JOB: u16 = 0x02;
pub const VALIDATE_JOB: u16 = 0x04;
pub const CREATE_JOB: u16 = 0x05;
pub const SEND_DOCUMENT: u16 = 0x06;
pub const CANCEL_JOB: u16 = 0x08;
pub const GET_JOB_ATTRIBUTES: u16 = 0x09;
pub const GET_JOBS: u16 = 0x0a;
pub const GET_PRINTER_ATTRIBUTES: u16 = 0x0b;

const PRINTER_FIELDS: &[&str] = &[
    "printer-name", "printer-make-and-model", "printer-location", "printer-uuid",
    "printer-more-info", "printer-state", "printer-state-reasons", "printer-is-accepting-jobs",
    "operations-supported", "document-format-supported", "urf-supported",
    "pwg-raster-document-type-supported", "pwg-raster-document-resolution-supported",
    "pwg-raster-document-sheet-back", "media-supported", "media-default", "media-ready",
    "color-supported", "print-color-mode-supported", "sides-supported", "print-quality-supported",
    "copies-supported", "page-ranges-supported", "orientation-requested-supported",
    "marker-names", "marker-colors", "marker-levels", "marker-types", "marker-low-levels",
];
const JOB_FIELDS: &[&str] = &[
    "job-id", "job-name", "job-state", "job-state-reasons",
    "job-impressions-completed", "job-media-sheets-completed",
];

impl Attribute {
    pub fn new(name: &str, value: Value) -> Self {
        Self { name: name.into(), values: vec![value] }
    }

    pub fn text(name: &str, tag: u8, value: &str) -> Self {
        Self::new(name, Value::String(tag, value.into()))
    }

    fn requested(fields: &[&str]) -> Self {
        Self {
            name: "requested-attributes".into(),
            values: fields.iter().map(|s| Value::String(0x44, (*s).into())).collect(),
        }
    }
}

impl Group {
    fn strings(&self, name: &str) -> Vec<String> {
        self.values(name).iter().filter_map(Value::as_str).map(str::to_owned).collect()
    }

    fn text(&self, name: &str) -> String {
        self.values(name).first().and_then(Value::as_str).unwrap_or_default().into()
    }

    fn numbers(&self, name: &str) -> Vec<i32> {
        self.values(name).iter().filter_map(Value::as_i32).collect()
    }

    fn number(&self, name: &str) -> Option<i32> {
        self.values(name).first().and_then(Value::as_i32)
    }

    fn boolean(&self, name: &str) -> Option<bool> {
        if let Some(Value::Boolean(value)) = self.values(name).first() { Some(*value) } else { None }
    }

    fn capabilities(&self) -> PrinterCapabilities {
        let sides = self.strings("sides-supported");
        let modes = self.strings("print-color-mode-supported");
        let names = self.strings("marker-names");
        let colors = self.strings("marker-colors");
        let kinds = self.strings("marker-types");
        let levels = self.numbers("marker-levels");
        let low = self.numbers("marker-low-levels");
        let markers = (0..names.len().max(levels.len()).max(colors.len()).max(kinds.len())).map(|i| MarkerSupply {
            name: names.get(i).cloned().unwrap_or_default(),
            color_hex: colors.get(i).cloned().unwrap_or_default(),
            kind: kinds.get(i).cloned().unwrap_or_default(),
            level_pct: levels.get(i).copied().unwrap_or(-1),
            low_level_pct: low.get(i).copied().unwrap_or(-1),
        }).collect();
        PrinterCapabilities {
            name: self.text("printer-name"), model: self.text("printer-make-and-model"),
            uuid: self.text("printer-uuid"), location: self.text("printer-location"),
            adminurl: self.text("printer-more-info"), tls_fingerprint: None,
            formats: self.strings("document-format-supported"),
            operations: self.numbers("operations-supported").into_iter().filter_map(|n| n.try_into().ok()).collect(),
            urf: self.strings("urf-supported"),
            pwg_types: self.strings("pwg-raster-document-type-supported"),
            pwg_resolutions: self.values("pwg-raster-document-resolution-supported").iter().filter_map(|v| {
                match *v {
                    Value::Resolution(x, y, 3) if x == y && x > 0 => Some(x as u32),
                    Value::Resolution(x, y, 4) if x == y && x > 0 => Some((x as f64 * 2.54).round() as u32),
                    _ => None,
                }
            }).collect(),
            sheet_back: self.text("pwg-raster-document-sheet-back"),
            media: self.strings("media-supported"), media_ready: self.strings("media-ready"),
            media_default: self.values("media-default").first().and_then(Value::as_str).map(str::to_owned),
            color: self.boolean("color-supported").unwrap_or_else(|| modes.iter().any(|m| m == "color")),
            color_modes: modes,
            duplex_long: sides.iter().any(|s| s == "two-sided-long-edge"),
            duplex_short: sides.iter().any(|s| s == "two-sided-short-edge"),
            qualities: self.numbers("print-quality-supported"),
            orientations: self.numbers("orientation-requested-supported"),
            copies: match self.values("copies-supported").first() {
                Some(Value::Range(a, b)) => Some((*a, *b)), _ => None,
            },
            page_ranges_supported: self.boolean("page-ranges-supported").unwrap_or(false),
            state: match self.number("printer-state") {
                Some(3) => PrinterState::Idle, Some(4) => PrinterState::Processing,
                Some(5) => PrinterState::Stopped, _ => PrinterState::Unknown,
            },
            accepting_jobs: self.boolean("printer-is-accepting-jobs"),
            reasons: self.strings("printer-state-reasons"), markers,
        }
    }

    fn job(&self) -> Result<PrintJobStatus> {
        let count = |key| self.number(key).unwrap_or(0).max(0) as u32;
        let state = match self.number("job-state") {
            Some(3) | None => PrintJobState::Pending,
            Some(4) => PrintJobState::Held,
            Some(5) => PrintJobState::Processing,
            Some(6) => PrintJobState::Stopped,
            Some(7) => PrintJobState::Canceled,
            Some(8) => PrintJobState::Aborted,
            Some(9) => PrintJobState::Completed,
            _ => return Err(PrintError::Invalid("Invalid IPP job-state".into())),
        };
        let remote_id = self.number("job-id").filter(|id| *id > 0)
            .ok_or_else(|| PrintError::Invalid("Missing IPP job-id".into()))?;
        Ok(PrintJobStatus {
            remote_id: Some(remote_id), title: self.text("job-name"), state,
            reasons: self.strings("job-state-reasons"),
            impressions_completed: count("job-impressions-completed"),
            sheets_completed: count("job-media-sheets-completed"),
            ..PrintJobStatus::default()
        })
    }
}

/// A ticket and the document it describes share the same negotiated format
/// for Validate-Job, Create-Job and the eventual upload.
pub struct Job<'a> {
    pub title: &'a str,
    pub ticket: &'a PrintTicket,
    pub document: &'a PrintDocument,
    pub capabilities: &'a PrinterCapabilities,
}

impl Job<'_> {
    fn attributes(&self, format: &str) -> Result<Group> {
        let t = self.ticket;
        t.validate()?;
        let mut attributes = vec![
            Attribute::new("copies", Value::Integer(t.copies.into())),
            Attribute::text("sides", 0x44, t.duplex.keyword()),
            Attribute::new("print-quality", Value::Enum(t.quality.ipp())),
        ];
        if t.color_mode != ColorMode::Auto || self.capabilities.color_modes.iter().any(|m| m == "auto") {
            attributes.push(Attribute::text("print-color-mode", 0x44, t.color_mode.keyword()));
        }
        if t.media_source.is_some() || matches!(t.paper, PaperSize::CustomMm(..)) {
            let (w, h) = t.paper.points();
            let dimension = |key, points: f32| Attribute::new(key, Value::Integer((points * 2540. / 72.).round() as i32));
            let mut media = vec![Attribute::new("media-size", Value::Collection(vec![
                dimension("x-dimension", w), dimension("y-dimension", h),
            ]))];
            if let Some(source) = &t.media_source {
                media.push(Attribute::text("media-source", 0x44, source));
            }
            attributes.push(Attribute::new("media-col", Value::Collection(media)));
        } else {
            attributes.push(Attribute::text("media", 0x44, &t.paper.keyword()));
        }
        let remote_pages = self.capabilities.page_ranges_supported && format == "application/pdf";
        if let PageRange::Range(ranges) = &t.page_range {
            if remote_pages {
                attributes.push(Attribute {
                    name: "page-ranges".into(),
                    values: ranges.iter().map(|&(a, b)| Value::Range(a as i32, b as i32)).collect(),
                });
            }
        }
        let direct_pdf = matches!(self.document, PrintDocument::PdfBytes(_) | PrintDocument::PdfFile(_))
            && format == "application/pdf" && (remote_pages || t.page_range == PageRange::All)
            && !matches!(t.scale, ScaleMode::Percent(n) if n != 100);
        if direct_pdf || matches!(format, "image/jpeg" | "image/png") {
            let orientation = if t.orientation == Orientation::Portrait { 3 } else { 4 };
            attributes.push(Attribute::new("orientation-requested", Value::Enum(orientation)));
            let scale = match t.scale {
                ScaleMode::FitToPage => "fit",
                ScaleMode::FillPage | ScaleMode::Borderless => "fill",
                ScaleMode::ActualSize | ScaleMode::Percent(_) => "none",
            };
            attributes.push(Attribute::text("print-scaling", 0x44, scale));
        }
        Ok(Group { tag: 2, attributes })
    }
}

pub struct IppClient<T> {
    transport: T,
    version: (u8, u8),
    request_id: u32,
    options: http::Options,
}

impl<T: IppTransport> IppClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport, version: (2, 0), request_id: 0, options: http::Options::default() }
    }

    pub fn version(&self) -> (u8, u8) { self.version }

    pub fn expect_continue(&mut self, enable: bool) { self.options.expect_continue = enable; }

    /// Scoped to this printer. The transport does not follow redirects.
    pub fn set_basic_auth(&mut self, user: &str, password: &str) {
        self.options.basic = Some(makepad_network::digest::base64_encode(format!("{user}:{password}").as_bytes()));
    }

    fn request(
        &mut self, code: u16, attrs: Vec<Attribute>, job: Option<Group>,
        mut body: Option<&mut Body<'_>>, progress: &mut Progress<'_>,
    ) -> Result<Message> {
        let mut attributes = vec![
            Attribute::text("attributes-charset", 0x47, "utf-8"),
            Attribute::text("attributes-natural-language", 0x48, "en"),
            Attribute::text("printer-uri", 0x45, self.transport.uri()),
        ];
        attributes.extend(attrs);
        let mut groups = vec![Group { tag: 1, attributes }];
        groups.extend(job);
        let mut message = Message { version: self.version, code, request_id: 0, groups };
        loop {
            self.request_id = self.request_id % i32::MAX as u32 + 1;
            message.request_id = self.request_id;
            message.version = self.version;
            let response = http::post(&mut self.transport, &self.options, &message.encode()?, body.as_deref_mut(), progress)?;
            let (reply, used) = Message::decode(&response)?;
            if reply.request_id != self.request_id || used != response.len() {
                return Err(PrintError::Invalid("Mismatched or trailing IPP response".into()));
            }
            if reply.code == 0x0503 && self.version == (2, 0) {
                self.version = (1, 1);
                continue;
            }
            if reply.code > 0x00ff {
                let reason = reply.values("status-message").first().and_then(Value::as_str).unwrap_or_default();
                return Err(PrintError::Ipp(reply.code, reason.into()));
            }
            return Ok(reply);
        }
    }

    fn operation(&mut self, code: u16, attrs: Vec<Attribute>, job: Option<Group>) -> Result<Message> {
        self.request(code, attrs, job, None, &mut |_| true)
    }

    pub fn get_printer_attributes(&mut self) -> Result<PrinterCapabilities> {
        let reply = self.operation(GET_PRINTER_ATTRIBUTES, vec![Attribute::requested(PRINTER_FIELDS)], None)?;
        let mut caps = reply.groups.iter().find(|g| g.tag == 4)
            .ok_or_else(|| PrintError::Invalid("Missing printer attributes".into()))?.capabilities();
        caps.tls_fingerprint = self.transport.tls_fingerprint();
        Ok(caps)
    }

    pub fn validate_job(&mut self, job: &Job<'_>) -> Result<()> {
        let format = negotiate_format_for_ticket(job.document, job.ticket, job.capabilities)?;
        self.operation(VALIDATE_JOB, vec![Attribute::text("document-format", 0x49, format)],
            Some(job.attributes(format)?))?;
        Ok(())
    }

    pub fn create_job(&mut self, job: &Job<'_>) -> Result<i32> {
        let format = negotiate_format_for_ticket(job.document, job.ticket, job.capabilities)?;
        let reply = self.operation(CREATE_JOB, vec![Attribute::text("job-name", 0x42, job.title)],
            Some(job.attributes(format)?))?;
        job_id(&reply)
    }

    pub fn send_document(&mut self, id: i32, job: &Job<'_>, progress: &mut Progress<'_>) -> Result<()> {
        let format = negotiate_format_for_ticket(job.document, job.ticket, job.capabilities)?;
        let attrs = vec![
            Attribute::new("job-id", Value::Integer(id)),
            Attribute::text("document-format", 0x49, format),
            Attribute::new("last-document", Value::Boolean(true)),
        ];
        self.request(SEND_DOCUMENT, attrs, None,
            Some(&mut |out| write_document(job.document, job.ticket, job.capabilities, format, out)), progress)?;
        Ok(())
    }

    pub fn print_job(&mut self, job: &Job<'_>, progress: &mut Progress<'_>) -> Result<i32> {
        let format = negotiate_format_for_ticket(job.document, job.ticket, job.capabilities)?;
        let attrs = vec![
            Attribute::text("job-name", 0x42, job.title),
            Attribute::text("document-format", 0x49, format),
        ];
        let reply = self.request(PRINT_JOB, attrs, Some(job.attributes(format)?),
            Some(&mut |out| write_document(job.document, job.ticket, job.capabilities, format, out)), progress)?;
        job_id(&reply)
    }

    pub fn submit(&mut self, job: &Job<'_>, progress: &mut Progress<'_>) -> Result<i32> {
        if !job.capabilities.operations.contains(&CREATE_JOB) {
            return self.print_job(job, progress);
        }
        let id = self.create_job(job)?;
        if let Err(error) = self.send_document(id, job, progress) {
            // A partial upload must not leave the printer waiting for another document.
            if let Err(cancel) = self.cancel_job(id) {
                return Err(PrintError::Io(format!("{error}. Could not cancel job {id} ({cancel})")));
            }
            return Err(error);
        }
        Ok(id)
    }

    pub fn get_job_attributes(&mut self, id: i32) -> Result<PrintJobStatus> {
        let reply = self.operation(GET_JOB_ATTRIBUTES, vec![
            Attribute::new("job-id", Value::Integer(id)), Attribute::requested(JOB_FIELDS),
        ], None)?;
        let job = reply.groups.iter().find(|g| g.tag == 2)
            .ok_or_else(|| PrintError::Invalid("Missing job attributes".into()))?.job()?;
        if job.remote_id != Some(id) { return Err(PrintError::Invalid("Unexpected job-id".into())); }
        Ok(job)
    }

    pub fn get_jobs(&mut self) -> Result<Vec<PrintJobStatus>> {
        let reply = self.operation(GET_JOBS, vec![Attribute::requested(JOB_FIELDS)], None)?;
        reply.groups.iter().filter(|g| g.tag == 2).map(Group::job).collect()
    }

    pub fn cancel_job(&mut self, id: i32) -> Result<()> {
        self.operation(CANCEL_JOB, vec![Attribute::new("job-id", Value::Integer(id))], None)?;
        Ok(())
    }
}

fn job_id(reply: &Message) -> Result<i32> {
    reply.values("job-id").first().and_then(Value::as_i32).filter(|id| *id > 0)
        .ok_or_else(|| PrintError::Invalid("Printer did not return a job-id".into()))
}
