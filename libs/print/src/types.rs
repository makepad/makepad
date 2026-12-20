use std::{fmt, io, sync::Arc};

pub type Result<T> = std::result::Result<T, PrintError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrintError {
    Io(String),
    Invalid(String),
    Http(u16),
    Ipp(u16, String),
    CertChanged { host_port: String, old_hex: String, new_hex: String },
    Canceled,
}

impl From<io::Error> for PrintError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl fmt::Display for PrintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(s) | Self::Io(s) => f.write_str(s),
            Self::Http(401) => f.write_str("Printer authentication required"),
            Self::Http(426) => f.write_str("Printer requires a secure connection"),
            Self::Http(status) => write!(f, "Printer returned HTTP {status}"),
            Self::Ipp(code, msg) => write!(f, "Printer returned IPP {code:#06x} {msg}"),
            Self::CertChanged { host_port, .. } => write!(f, "Certificate changed for {host_port}"),
            Self::Canceled => f.write_str("Printing canceled"),
        }
    }
}

impl std::error::Error for PrintError {}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PaperSize {
    #[default]
    A4,
    Letter,
    Legal,
    Photo4x6,
    Photo5x7,
    CustomMm(f32, f32),
}

impl PaperSize {
    pub fn points(self) -> (f32, f32) {
        match self {
            Self::A4 => Self::CustomMm(210., 297.).points(),
            Self::Letter => (612., 792.),
            Self::Legal => (612., 1008.),
            Self::Photo4x6 => (288., 432.),
            Self::Photo5x7 => (360., 504.),
            Self::CustomMm(w, h) => (w * 72. / 25.4, h * 72. / 25.4),
        }
    }

    pub fn keyword(self) -> String {
        match self {
            Self::A4 => "iso_a4_210x297mm",
            Self::Letter => "na_letter_8.5x11in",
            Self::Legal => "na_legal_8.5x14in",
            Self::Photo4x6 => "na_index-4x6_4x6in",
            Self::Photo5x7 => "na_5x7_5x7in",
            Self::CustomMm(w, h) => return format!("custom_photo_{w}x{h}mm"),
        }.into()
    }

    pub fn from_keyword(s: &str) -> Option<Self> {
        match s {
            "A4" | "iso_a4_210x297mm" => Some(Self::A4),
            "Letter" | "na_letter_8.5x11in" => Some(Self::Letter),
            "Legal" | "na_legal_8.5x14in" => Some(Self::Legal),
            "4x6" | "na_index-4x6_4x6in" => Some(Self::Photo4x6),
            "5x7" | "na_5x7_5x7in" => Some(Self::Photo5x7),
            _ => {
                let (w, h) = s.strip_prefix("custom_photo_")?.strip_suffix("mm")?.split_once('x')?;
                let (w, h) = (w.parse::<f32>().ok()?, h.parse::<f32>().ok()?);
                (w.is_finite() && h.is_finite() && w > 0. && h > 0.).then_some(Self::CustomMm(w, h))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMode { #[default] Auto, Color, Monochrome }

impl ColorMode {
    pub fn keyword(self) -> &'static str {
        match self { Self::Auto => "auto", Self::Color => "color", Self::Monochrome => "monochrome" }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DuplexMode { #[default] OneSided, LongEdge, ShortEdge }

impl DuplexMode {
    pub fn keyword(self) -> &'static str {
        match self {
            Self::OneSided => "one-sided",
            Self::LongEdge => "two-sided-long-edge",
            Self::ShortEdge => "two-sided-short-edge",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Orientation { #[default] Portrait, Landscape }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScaleMode { #[default] FitToPage, FillPage, Borderless, ActualSize, Percent(u16) }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrintQuality { Draft, #[default] Normal, High }

impl PrintQuality {
    pub fn ipp(self) -> i32 {
        match self { Self::Draft => 3, Self::Normal => 4, Self::High => 5 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PageRange {
    #[default]
    All,
    /// One-based, inclusive, in ascending order with no overlaps.
    Range(Vec<(u32, u32)>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrintTicket {
    pub printer_id: String,
    pub copies: u16,
    pub page_range: PageRange,
    pub color_mode: ColorMode,
    pub duplex: DuplexMode,
    pub paper: PaperSize,
    pub orientation: Orientation,
    pub scale: ScaleMode,
    pub quality: PrintQuality,
    pub media_source: Option<String>,
}

impl Default for PrintTicket {
    fn default() -> Self {
        Self {
            printer_id: String::new(), copies: 1, page_range: PageRange::All,
            color_mode: ColorMode::Auto, duplex: DuplexMode::OneSided, paper: PaperSize::A4,
            orientation: Orientation::Portrait, scale: ScaleMode::FitToPage,
            quality: PrintQuality::Normal, media_source: None,
        }
    }
}

impl PrintTicket {
    pub fn points(&self) -> (f32, f32) {
        let (w, h) = self.paper.points();
        if self.orientation == Orientation::Landscape { (h, w) } else { (w, h) }
    }

    pub fn validate(&self) -> Result<()> {
        let (w, h) = self.points();
        if !w.is_finite() || !h.is_finite() || w <= 0. || h <= 0.
            || !(1..=999).contains(&self.copies) || self.scale == ScaleMode::Percent(0) {
            return Err(PrintError::Invalid("Invalid paper, scale or copy count".into()));
        }
        if let PageRange::Range(ranges) = &self.page_range {
            let mut last = 0;
            if ranges.is_empty() || ranges.iter().any(|&(a, b)| {
                let invalid = a <= last || a > b || b > i32::MAX as u32;
                last = b;
                invalid
            }) {
                return Err(PrintError::Invalid("Expected ascending, non-overlapping page ranges".into()));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MarkerSupply {
    pub name: String,
    pub color_hex: String,
    pub kind: String,
    pub level_pct: i32,
    pub low_level_pct: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrinterState { #[default] Unknown, Idle, Processing, Stopped }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrinterCapabilities {
    pub name: String,
    pub model: String,
    pub location: String,
    pub uuid: String,
    pub adminurl: String,
    pub tls_fingerprint: Option<String>,
    pub formats: Vec<String>,
    pub operations: Vec<u16>,
    pub urf: Vec<String>,
    pub pwg_types: Vec<String>,
    pub pwg_resolutions: Vec<u32>,
    pub sheet_back: String,
    pub media: Vec<String>,
    pub media_ready: Vec<String>,
    pub media_default: Option<String>,
    pub color: bool,
    pub color_modes: Vec<String>,
    pub duplex_long: bool,
    pub duplex_short: bool,
    pub qualities: Vec<i32>,
    pub orientations: Vec<i32>,
    pub copies: Option<(i32, i32)>,
    pub page_ranges_supported: bool,
    pub markers: Vec<MarkerSupply>,
    pub state: PrinterState,
    pub reasons: Vec<String>,
    pub accepting_jobs: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transport { #[default] Ipp, Raw9100, Usb }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrinterInfo {
    pub id: String,
    pub name: String,
    pub uri: String,
    /// Requires explicit user selection, even after a TLS failure.
    pub fallback_uri: Option<String>,
    pub transport: Transport,
    pub default_paper: PaperSize,
    pub default_duplex: DuplexMode,
    pub default_color: ColorMode,
    pub pinned_cert_sha256: Option<String>,
    pub capabilities: Arc<PrinterCapabilities>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrintJobState {
    #[default]
    Pending, Uploading, Held, Processing, Stopped, Canceled, Aborted, Completed, Failed,
}

impl PrintJobState {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Canceled | Self::Aborted | Self::Completed | Self::Failed)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrintJobStatus {
    pub id: u64,
    pub printer_id: String,
    pub title: String,
    pub remote_id: Option<i32>,
    pub state: PrintJobState,
    pub bytes_sent: u64,
    pub impressions_completed: u32,
    pub sheets_completed: u32,
    pub reasons: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrintSnapshot {
    pub default_printer: Option<String>,
    pub printers: Vec<PrinterInfo>,
    pub discovered: Vec<PrinterInfo>,
    pub jobs: Vec<PrintJobStatus>,
    pub error: Option<PrintError>,
}
