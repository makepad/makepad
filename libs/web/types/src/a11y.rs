#![forbid(unsafe_code)]

use crate::geom::{Point, Rect, Size};
use makepad_compact_str::CompactStr;
use std::fmt;

/// Semantic role aligned with WAI-ARIA 1.2 + HTML-AAM, mapping cleanly to `makepad_a11y::Role`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum WebA11yRole {
    #[default]
    Generic = 0,
    Document = 1, Group = 2, Region = 3, Main = 4, Navigation = 5, Banner = 6,
    ContentInfo = 7, Complementary = 8, Search = 9, Form = 10, Article = 11, Figure = 12,
    Heading = 13, Paragraph = 14, StaticText = 15, List = 16, ListItem = 17,
    Table = 18, Row = 19, Cell = 20, ColumnHeader = 21, RowHeader = 22, Grid = 23,
    Tree = 24, TreeItem = 25, Separator = 26, Note = 27, Toolbar = 28,
    Status = 29, Alert = 30, Log = 31, Timer = 32, Tooltip = 33, Dialog = 34, AlertDialog = 35,
    // Interactive controls
    Button = 36, ToggleButton = 37, Link = 38, TextBox = 39, SearchBox = 40, PasswordBox = 41,
    TextArea = 42, CheckBox = 43, Radio = 44, RadioGroup = 45, Switch = 46, ComboBox = 47,
    ListBox = 48, Option = 49, Menu = 50, MenuBar = 51, MenuItem = 52, MenuItemCheckBox = 53,
    MenuItemRadio = 54, TabList = 55, Tab = 56, TabPanel = 57, Slider = 58, SpinButton = 59,
    ProgressBar = 60, Meter = 61, DisclosureButton = 62, ColorWell = 63, FileUpload = 64,
    // Media & embedded
    Img = 65, Canvas = 66, Video = 67, Audio = 68, Iframe = 69,
}

const ROLE_STRS: [&str; 70] = [
    "generic", "document", "group", "region", "main", "navigation", "banner",
    "contentinfo", "complementary", "search", "form", "article", "figure",
    "heading", "paragraph", "text", "list", "listitem",
    "table", "row", "cell", "columnheader", "rowheader", "grid",
    "tree", "treeitem", "separator", "note", "toolbar",
    "status", "alert", "log", "timer", "tooltip", "dialog", "alertdialog",
    "button", "togglebutton", "link", "textbox", "searchbox", "passwordbox",
    "textarea", "checkbox", "radio", "radiogroup", "switch", "combobox",
    "listbox", "option", "menu", "menubar", "menuitem", "menuitemcheckbox",
    "menuitemradio", "tablist", "tab", "tabpanel", "slider", "spinbutton",
    "progressbar", "meter", "disclosure", "colorwell", "fileupload",
    "img", "canvas", "video", "audio", "iframe",
];

impl WebA11yRole {
    pub fn as_str(self) -> &'static str {
        ROLE_STRS[self as usize]
    }

    pub fn from_str(s: &str) -> Option<Self> {
        let lower = s.trim().to_ascii_lowercase();
        Some(match lower.as_str() {
            "generic" => Self::Generic,
            "document" | "application" => Self::Document,
            "group" | "rowgroup" => Self::Group,
            "region" => Self::Region,
            "main" => Self::Main,
            "navigation" | "nav" => Self::Navigation,
            "banner" => Self::Banner,
            "contentinfo" => Self::ContentInfo,
            "complementary" => Self::Complementary,
            "search" => Self::Search,
            "form" => Self::Form,
            "article" | "feed" => Self::Article,
            "figure" => Self::Figure,
            "heading" => Self::Heading,
            "paragraph" => Self::Paragraph,
            "text" | "statictext" => Self::StaticText,
            "list" | "directory" => Self::List,
            "listitem" => Self::ListItem,
            "table" => Self::Table,
            "row" => Self::Row,
            "cell" | "gridcell" => Self::Cell,
            "columnheader" => Self::ColumnHeader,
            "rowheader" => Self::RowHeader,
            "grid" | "treegrid" => Self::Grid,
            "tree" => Self::Tree,
            "treeitem" => Self::TreeItem,
            "separator" => Self::Separator,
            "note" | "blockquote" => Self::Note,
            "toolbar" => Self::Toolbar,
            "status" => Self::Status,
            "alert" => Self::Alert,
            "log" | "marquee" => Self::Log,
            "timer" => Self::Timer,
            "tooltip" => Self::Tooltip,
            "dialog" => Self::Dialog,
            "alertdialog" => Self::AlertDialog,
            "button" => Self::Button,
            "togglebutton" | "toggle" => Self::ToggleButton,
            "link" => Self::Link,
            "textbox" | "input" => Self::TextBox,
            "searchbox" => Self::SearchBox,
            "passwordbox" | "password" => Self::PasswordBox,
            "textarea" => Self::TextArea,
            "checkbox" => Self::CheckBox,
            "radio" => Self::Radio,
            "radiogroup" => Self::RadioGroup,
            "switch" => Self::Switch,
            "combobox" | "select" => Self::ComboBox,
            "listbox" => Self::ListBox,
            "option" => Self::Option,
            "menu" => Self::Menu,
            "menubar" => Self::MenuBar,
            "menuitem" => Self::MenuItem,
            "menuitemcheckbox" => Self::MenuItemCheckBox,
            "menuitemradio" => Self::MenuItemRadio,
            "tablist" => Self::TabList,
            "tab" => Self::Tab,
            "tabpanel" => Self::TabPanel,
            "slider" => Self::Slider,
            "spinbutton" => Self::SpinButton,
            "progressbar" => Self::ProgressBar,
            "meter" => Self::Meter,
            "disclosure" | "disclosurebutton" => Self::DisclosureButton,
            "colorwell" => Self::ColorWell,
            "fileupload" => Self::FileUpload,
            "img" | "image" | "graphics-document" => Self::Img,
            "canvas" => Self::Canvas,
            "video" => Self::Video,
            "audio" => Self::Audio,
            "iframe" => Self::Iframe,
            _ => return None,
        })
    }

    pub fn is_interactive(self) -> bool {
        matches!(
            self,
            Self::Button | Self::ToggleButton | Self::Link | Self::TextBox | Self::SearchBox
                | Self::PasswordBox | Self::TextArea | Self::CheckBox | Self::Radio | Self::Switch
                | Self::ComboBox | Self::ListBox | Self::Option | Self::MenuItem
                | Self::MenuItemCheckBox | Self::MenuItemRadio | Self::Tab | Self::Slider
                | Self::SpinButton | Self::DisclosureButton | Self::ColorWell | Self::FileUpload
        )
    }

    pub fn is_text_input(self) -> bool {
        matches!(self, Self::TextBox | Self::SearchBox | Self::PasswordBox | Self::TextArea | Self::SpinButton)
    }

    pub fn is_landmark(self) -> bool {
        matches!(
            self,
            Self::Main | Self::Navigation | Self::Banner | Self::ContentInfo
                | Self::Complementary | Self::Search | Self::Form | Self::Region
        )
    }
}

impl fmt::Display for WebA11yRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
}

/// Bitset of semantic & geometry states on a web node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WebA11yStates(pub u32);

impl WebA11yStates {
    pub const FOCUSABLE: Self = Self(1 << 0);
    pub const FOCUSED: Self = Self(1 << 1);
    pub const DISABLED: Self = Self(1 << 2);
    pub const SELECTED: Self = Self(1 << 3);
    pub const EXPANDED: Self = Self(1 << 4);
    pub const COLLAPSED: Self = Self(1 << 5);
    pub const PRESSED: Self = Self(1 << 6);
    pub const READ_ONLY: Self = Self(1 << 7);
    pub const REQUIRED: Self = Self(1 << 8);
    pub const INVALID: Self = Self(1 << 9);
    pub const BUSY: Self = Self(1 << 10);
    pub const MODAL: Self = Self(1 << 11);
    pub const EDITABLE: Self = Self(1 << 12);
    pub const MULTILINE: Self = Self(1 << 13);
    pub const PROTECTED: Self = Self(1 << 14);
    pub const VISITED: Self = Self(1 << 15);
    pub const IN_VIEWPORT: Self = Self(1 << 16);
    pub const OFFSCREEN: Self = Self(1 << 17);
    pub const OCCLUDED: Self = Self(1 << 18);
    pub const CLICKABLE: Self = Self(1 << 19);
    pub const SCROLLABLE: Self = Self(1 << 20);
    pub const MULTISELECT: Self = Self(1 << 21);
    pub const HAS_POPUP: Self = Self(1 << 22);
    pub const CURRENT: Self = Self(1 << 23);

    pub const fn empty() -> Self { Self(0) }
    pub const fn is_empty(self) -> bool { self.0 == 0 }
    pub const fn contains(self, other: Self) -> bool { (self.0 & other.0) == other.0 && other.0 != 0 }
    pub fn insert(&mut self, other: Self) { self.0 |= other.0; }
    pub fn remove(&mut self, other: Self) { self.0 &= !other.0; }
    pub fn set(&mut self, other: Self, on: bool) { if on { self.0 |= other.0; } else { self.0 &= !other.0; } }

    pub fn short_tokens(self) -> Vec<&'static str> {
        const PAIRS: [(WebA11yStates, &str); 18] = [
            (WebA11yStates::REQUIRED, "req"), (WebA11yStates::DISABLED, "dis"),
            (WebA11yStates::FOCUSED, "foc"), (WebA11yStates::READ_ONLY, "ro"),
            (WebA11yStates::SELECTED, "sel"), (WebA11yStates::EXPANDED, "exp"),
            (WebA11yStates::COLLAPSED, "col"), (WebA11yStates::PRESSED, "prs"),
            (WebA11yStates::INVALID, "inv"), (WebA11yStates::BUSY, "busy"),
            (WebA11yStates::MODAL, "modal"), (WebA11yStates::PROTECTED, "protected"),
            (WebA11yStates::OFFSCREEN, "off"), (WebA11yStates::OCCLUDED, "occ"),
            (WebA11yStates::SCROLLABLE, "scroll"), (WebA11yStates::MULTISELECT, "msel"),
            (WebA11yStates::HAS_POPUP, "popup"), (WebA11yStates::CURRENT, "cur"),
        ];
        PAIRS.iter().filter(|&&(b, _)| self.contains(b)).map(|&(_, t)| t).collect()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WebA11yToggle { #[default] None = 0, Off = 1, On = 2, Mixed = 3 }

impl WebA11yToggle {
    pub fn as_str(self) -> &'static str {
        match self { Self::None => "none", Self::Off => "off", Self::On => "on", Self::Mixed => "mixed" }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WebA11yLive { #[default] Off = 0, Polite = 1, Assertive = 2 }

impl WebA11yLive {
    pub fn as_str(self) -> &'static str {
        match self { Self::Off => "off", Self::Polite => "polite", Self::Assertive => "assertive" }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WebA11yRange { pub min: f64, pub max: f64, pub now: f64, pub step: f64 }

/// Compact element reference assigned per document (`@e1`, `@e2`, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WebA11yRef(pub u32);

impl WebA11yRef {
    pub fn format_tag(self) -> String { format!("@e{}", self.0) }
    pub fn parse_tag(s: &str) -> Option<Self> {
        let digits = s.trim().strip_prefix("@e").or_else(|| s.trim().strip_prefix('e'))?;
        let n = digits.parse::<u32>().ok()?;
        (n > 0).then_some(Self(n))
    }
}

impl fmt::Display for WebA11yRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "@e{}", self.0) }
}

/// Hard safety and token bounds for untrusted web page extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiContentLimits {
    pub max_nodes: usize,
    pub max_name_bytes: usize,
    pub max_value_bytes: usize,
    pub max_desc_bytes: usize,
    pub max_snapshot_bytes: usize,
    pub max_occlusion_probes: usize,
    pub max_depth: usize,
}

impl Default for AiContentLimits {
    fn default() -> Self {
        Self {
            max_nodes: 500, max_name_bytes: 256, max_value_bytes: 256, max_desc_bytes: 160,
            max_snapshot_bytes: 32 * 1024, max_occlusion_probes: 256, max_depth: 64,
        }
    }
}

impl AiContentLimits {
    pub fn clamped(self) -> Self {
        Self {
            max_nodes: self.max_nodes.clamp(1, 2000),
            max_name_bytes: self.max_name_bytes.clamp(16, 512),
            max_value_bytes: self.max_value_bytes.clamp(16, 512),
            max_desc_bytes: self.max_desc_bytes.clamp(16, 320),
            max_snapshot_bytes: self.max_snapshot_bytes.clamp(512, 64 * 1024),
            max_occlusion_probes: self.max_occlusion_probes.min(1024),
            max_depth: self.max_depth.clamp(1, 128),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebA11yFilter {
    pub interactive_only: bool,
    pub viewport_only: bool,
    pub root: Option<AiLocator>,
    pub limits: AiContentLimits,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebA11yOptionSummary {
    pub value: CompactStr,
    pub label: CompactStr,
    pub selected: bool,
    pub disabled: bool,
}

/// One node in the structured web accessibility snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct WebA11yNode {
    pub stable_key: u64,
    pub ref_id: Option<WebA11yRef>,
    pub parent_key: Option<u64>,
    pub depth: u16,
    pub role: WebA11yRole,
    pub tag: CompactStr,
    pub input_type: CompactStr,
    pub name: CompactStr,
    pub description: CompactStr,
    pub value: CompactStr,
    pub placeholder: CompactStr,
    pub href: CompactStr,
    pub states: WebA11yStates,
    pub toggle: WebA11yToggle,
    pub live: WebA11yLive,
    pub level: u8,
    pub range: Option<WebA11yRange>,
    pub options: Vec<WebA11yOptionSummary>,
    pub bounds: Rect,
    pub clipped_bounds: Rect,
    pub hit_point: Option<Point>,
    pub is_captcha: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiPermissionKind {
    Camera, Microphone, Geolocation, Notifications, WebRtc, WebGl, WebGpu, ClipboardRead, Midi, FileSystem,
}

impl AiPermissionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Camera => "camera", Self::Microphone => "microphone",
            Self::Geolocation => "geolocation", Self::Notifications => "notifications",
            Self::WebRtc => "webrtc", Self::WebGl => "webgl", Self::WebGpu => "webgpu",
            Self::ClipboardRead => "clipboard-read", Self::Midi => "midi", Self::FileSystem => "filesystem",
        }
    }
}

impl fmt::Display for AiPermissionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiPermissionPrompt {
    pub prompt_id: u64,
    pub origin: CompactStr,
    pub kind: AiPermissionKind,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiSecurityNotice {
    CaptchaDetected { kind: CompactStr, container_ref: Option<WebA11yRef>, message: String },
    PermissionPromptPending { prompt_id: u64, kind: AiPermissionKind, origin: CompactStr },
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebA11ySnapshot {
    pub snapshot_id: u64,
    pub doc_id: u64,
    pub dom_generation: u64,
    pub url: String,
    pub title: String,
    pub viewport: Size,
    pub content_size: Size,
    pub scroll: Point,
    pub focused_ref: Option<WebA11yRef>,
    pub focused_key: Option<u64>,
    pub nodes: Vec<WebA11yNode>,
    pub total_candidates: usize,
    pub omitted_nodes: usize,
    pub truncated_by_bytes: bool,
    pub security_notices: Vec<AiSecurityNotice>,
}

/// Which part of a page the operating system's assistive technology gets at once. What the
/// viewport shows, the focus and `around` are always in it, with their ancestors, whatever
/// `max_nodes` says; the rest of the room goes to their neighbours in document order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebA11yWindow {
    /// The `stable_key` of the node to centre on; `None` follows the viewport.
    pub around: Option<u64>,
    pub max_nodes: usize,
}

impl Default for WebA11yWindow {
    fn default() -> Self { Self { around: None, max_nodes: 4096 } }
}

/// Incremental semantic diff between `base_snapshot_id` and `snapshot_id`.
#[derive(Clone, Debug, PartialEq)]
pub struct WebA11yNodeDelta {
    pub stable_key: u64,
    pub ref_id: Option<WebA11yRef>,
    pub role: WebA11yRole,
    pub name: CompactStr,
    pub changed_fields: Vec<(CompactStr, CompactStr, CompactStr)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebA11yRemoved {
    pub stable_key: u64,
    pub ref_id: Option<WebA11yRef>,
    pub role: WebA11yRole,
    pub name: CompactStr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebA11yDiff {
    pub base_snapshot_id: u64,
    pub snapshot_id: u64,
    pub doc_id: u64,
    pub dom_generation: u64,
    pub full_reset: bool,
    pub url_changed: Option<(String, String)>,
    pub title_changed: Option<(String, String)>,
    pub scroll_changed: Option<(Point, Point)>,
    pub focus_changed: Option<(Option<WebA11yRef>, Option<WebA11yRef>)>,
    pub added: Vec<WebA11yNode>,
    pub removed: Vec<WebA11yRemoved>,
    pub changed: Vec<WebA11yNodeDelta>,
    pub unchanged_count: usize,
    pub security_notices: Vec<AiSecurityNotice>,
    pub full_snapshot: Option<WebA11ySnapshot>,
}

/// How an action targets a DOM element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiLocator {
    Ref { ref_id: WebA11yRef, snapshot_id: Option<u64> },
    Css { selector: String, nth: usize },
    Aria { role: Option<WebA11yRole>, name: Option<String>, name_contains: Option<String>, nth: usize },
    /// A node of an OS snapshot, good while the DOM is the one it was taken of. Only the host
    /// makes one, for assistive technology; it is never granted to an AI.
    Part { stable_key: u64, doc_id: u64, dom_generation: u64 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiScrollAlign { Start, #[default] Nearest, Center, End }

/// Semantic browser page actions executed directly inside `PageSession`.
#[derive(Clone, Debug, PartialEq)]
pub enum AiBrowserAction {
    Click { target: AiLocator, button: u8 },
    DoubleClick { target: AiLocator },
    Hover { target: AiLocator },
    Focus { target: AiLocator },
    TypeText { target: Option<AiLocator>, text: String, submit: bool },
    ClearAndFill { target: AiLocator, text: String, submit: bool },
    PressKey { target: Option<AiLocator>, key: String, code: Option<String>, shift: bool, ctrl: bool, alt: bool, meta: bool },
    SelectOption { target: AiLocator, value: Option<String>, label: Option<String>, index: Option<usize> },
    SetChecked { target: AiLocator, checked: bool },
    SetRangeValue { target: AiLocator, value: f64 },
    ScrollIntoView { target: AiLocator, align: AiScrollAlign },
    ScrollBy { target: Option<AiLocator>, dx: f32, dy: f32 },
}

impl AiBrowserAction {
    /// The element the action names; `None` acts on the focus or the viewport.
    pub fn locator(&self) -> Option<&AiLocator> {
        match self {
            Self::Click { target, .. } | Self::DoubleClick { target } | Self::Hover { target } | Self::Focus { target }
            | Self::ClearAndFill { target, .. } | Self::SelectOption { target, .. } | Self::SetChecked { target, .. }
            | Self::SetRangeValue { target, .. } | Self::ScrollIntoView { target, .. } => Some(target),
            Self::TypeText { target, .. } | Self::PressKey { target, .. } | Self::ScrollBy { target, .. } => target.as_ref(),
        }
    }
}

/// The tab an action was authorized in: the profile's context and the tab's own placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiGrantScope {
    pub context_id: u128,
    pub tab_id: u64,
}

/// The control an action was authorized for, as it was then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiGrantTarget {
    /// The document node of the frame the control is in.
    pub frame_id: u32,
    pub node: u32,
    pub node_gen: u32,
    pub role: WebA11yRole,
    pub name: CompactStr,
    /// Where a link, a submit button or the option to pick leads: an address, or the option.
    pub leads_to: String,
    /// A password field.
    pub protected: bool,
}

/// One authorized action, bound to the tab, the document and the control the host showed the
/// person. The page resolves the action's locator again right before it acts, and anything but
/// the same control in the same document at the same address is refused.
#[derive(Clone, Debug, PartialEq)]
pub struct AiActionGrant {
    pub scope: AiGrantScope,
    pub doc_incarnation: u64,
    pub url: String,
    pub action: AiBrowserAction,
    /// `None` for an action on the viewport.
    pub target: Option<AiGrantTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiActionError {
    StaleElementRef { ref_id: String, reason: String, snapshot_generation: u64, current_generation: u64 },
    ElementNotFound { detail: String },
    ElementDisabled { detail: String },
    ElementNotEditable { detail: String },
    ElementOccluded { detail: String, occluder_tag: Option<String> },
    InvalidLocator { detail: String },
    InvalidArgument { detail: String },
    CaptchaDetected { kind: String, message: String },
    PermissionRequiresHuman { kind: AiPermissionKind, origin: CompactStr },
    NavigationDisallowed { url: String, reason: String },
    UnsupportedEngine { detail: String },
    /// The action would reach something other than what was authorized.
    NotAuthorized { detail: String },
}

impl fmt::Display for AiActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleElementRef { ref_id, reason, snapshot_generation, current_generation } =>
                write!(f, "stale element ref {ref_id}: {reason} (snapshot gen {snapshot_generation}, current gen {current_generation})"),
            Self::ElementNotFound { detail } => write!(f, "element not found: {detail}"),
            Self::ElementDisabled { detail } => write!(f, "element disabled: {detail}"),
            Self::ElementNotEditable { detail } => write!(f, "element not editable: {detail}"),
            Self::ElementOccluded { detail, occluder_tag } => match occluder_tag {
                Some(tag) => write!(f, "element occluded by <{tag}>: {detail}"),
                None => write!(f, "element occluded: {detail}"),
            },
            Self::InvalidLocator { detail } => write!(f, "invalid locator: {detail}"),
            Self::InvalidArgument { detail } => write!(f, "invalid argument: {detail}"),
            Self::CaptchaDetected { kind, message } => write!(f, "CAPTCHA ({kind}) blocked automated action: {message}"),
            Self::PermissionRequiresHuman { kind, origin } => write!(f, "permission '{kind}' for {origin} requires human interaction"),
            Self::NavigationDisallowed { url, reason } => write!(f, "navigation disallowed for {url}: {reason}"),
            Self::UnsupportedEngine { detail } => write!(f, "unsupported engine: {detail}"),
            Self::NotAuthorized { detail } => write!(f, "action not authorized: {detail}"),
        }
    }
}

impl std::error::Error for AiActionError {}

#[derive(Clone, Debug, PartialEq)]
pub struct AiActionResult {
    pub action: &'static str,
    pub target_ref: Option<WebA11yRef>,
    pub navigated: bool,
    pub dom_generation_before: u64,
    pub dom_generation_after: u64,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AiBatchItemResult {
    pub index: usize,
    pub outcome: Result<AiActionResult, AiActionError>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AiBatchResult {
    pub results: Vec<AiBatchItemResult>,
    pub completed: usize,
    pub stopped_early: bool,
    pub navigated: bool,
    pub diff: Option<WebA11yDiff>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiSettleOptions {
    pub timeout_ms: u64,
    pub quiet_ms: u64,
    pub ignore_continuous_anims: bool,
    pub max_raf_ticks: u32,
}

impl Default for AiSettleOptions {
    fn default() -> Self {
        Self { timeout_ms: 5_000, quiet_ms: 50, ignore_continuous_anims: true, max_raf_ticks: 2 }
    }
}

impl AiSettleOptions {
    pub fn clamped(self) -> Self {
        Self {
            timeout_ms: self.timeout_ms.min(30_000),
            quiet_ms: self.quiet_ms.min(5_000),
            ignore_continuous_anims: self.ignore_continuous_anims,
            max_raf_ticks: self.max_raf_ticks.min(32),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiWaitCondition {
    Settled,
    LoadComplete,
    SelectorVisible { selector: String },
    SelectorHidden { selector: String },
    RoleName { role: Option<WebA11yRole>, name_contains: String },
    TextPresent { text: String },
    UrlContains { substring: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AiSettleStatus {
    pub loading: bool,
    pub ready_state_complete: bool,
    pub inflight_subresources: usize,
    pub inflight_fetches: usize,
    pub inflight_xhrs: usize,
    pub pending_raf: bool,
    pub smooth_scroll_active: bool,
    pub dirty_pipeline: bool,
    pub pending_observers: bool,
    pub dom_generation: u64,
}

impl AiSettleStatus {
    pub fn is_quiet(&self, ignore_continuous_anims: bool) -> bool {
        !self.loading && self.ready_state_complete
            && self.inflight_subresources == 0 && self.inflight_fetches == 0 && self.inflight_xhrs == 0
            && !self.smooth_scroll_active && !self.dirty_pipeline && !self.pending_observers
            && (ignore_continuous_anims || !self.pending_raf)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiSettleReport {
    pub settled: bool,
    pub matched: bool,
    pub elapsed_ms: u64,
    pub status: AiSettleStatus,
    pub blockers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiNetworkEntry {
    pub id: u64,
    pub method: CompactStr,
    pub url: String,
    pub resource_kind: CompactStr,
    pub status: Option<u16>,
    pub mime: CompactStr,
    pub bytes: usize,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AiPageState {
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub ready_state: &'static str,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub viewport: Size,
    pub content_size: Size,
    pub scroll: Point,
    pub doc_id: u64,
    pub dom_generation: u64,
    pub active_element_ref: Option<WebA11yRef>,
    pub active_element_role: Option<WebA11yRole>,
    pub dom_nodes: usize,
    pub layout_boxes: usize,
    pub js_errors: usize,
    pub inflight_network: usize,
    pub pending_permissions: Vec<AiPermissionPrompt>,
    pub security_notices: Vec<AiSecurityNotice>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_roundtrip_and_categories() {
        for r in [
            WebA11yRole::Generic, WebA11yRole::Button, WebA11yRole::PasswordBox,
            WebA11yRole::ComboBox, WebA11yRole::Navigation, WebA11yRole::Iframe,
            WebA11yRole::DisclosureButton,
        ] {
            assert_eq!(WebA11yRole::from_str(r.as_str()), Some(r));
        }
        assert!(WebA11yRole::Button.is_interactive());
        assert!(WebA11yRole::PasswordBox.is_text_input());
        assert!(WebA11yRole::Main.is_landmark());
        assert!(!WebA11yRole::Heading.is_interactive());
        assert_eq!(WebA11yRole::from_str("IMAGE"), Some(WebA11yRole::Img));
    }

    #[test]
    fn ref_tag_parse_and_format() {
        assert_eq!(WebA11yRef::parse_tag("@e1"), Some(WebA11yRef(1)));
        assert_eq!(WebA11yRef::parse_tag("e42"), Some(WebA11yRef(42)));
        assert_eq!(WebA11yRef::parse_tag(" @e99 "), Some(WebA11yRef(99)));
        assert_eq!(WebA11yRef::parse_tag("@e0"), None);
        assert_eq!(WebA11yRef::parse_tag("bad"), None);
        assert_eq!(WebA11yRef(7).format_tag(), "@e7");
    }

    #[test]
    fn states_and_limits_and_settle_quiet() {
        let mut s = WebA11yStates::empty();
        s.insert(WebA11yStates::REQUIRED);
        s.insert(WebA11yStates::FOCUSED);
        s.set(WebA11yStates::DISABLED, true);
        assert_eq!(s.short_tokens(), vec!["req", "dis", "foc"]);
        s.set(WebA11yStates::DISABLED, false);
        assert!(!s.contains(WebA11yStates::DISABLED));

        let lim = AiContentLimits { max_nodes: 99999, max_snapshot_bytes: 10, ..Default::default() }.clamped();
        assert_eq!(lim.max_nodes, 2000);
        assert_eq!(lim.max_snapshot_bytes, 512);

        let st = AiSettleStatus { ready_state_complete: true, pending_raf: true, ..Default::default() };
        assert!(st.is_quiet(true));
        assert!(!st.is_quiet(false));
    }
}
