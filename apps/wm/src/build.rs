//! What a BINARY decides about the window manager it links.
//!
//! The desk is a library: the desktop `wm` binary and the all-in-one
//! builds (`apps/apps/wm-all`: the iOS build, and its desktop twin in the iOS
//! skin) are the same `App` with a different [`WmBuild`] — which app
//! crates are linked in as modules, whether processes exist at all, the
//! style the desk comes up in, and whether the assistant is seated
//! in-process. The binary sets it on `Cx` in its `app_main!` `configure:`
//! clause; `App::script_mod` reads it through the VM's `Cx` and startup
//! reads it from `cx`. No statics: the build rides on the one `Cx`.

use crate::desktop::DesktopStyle;
use makepad_app_module::AppModule;
use makepad_widgets::*;

#[derive(Clone, Copy)]
pub(crate) struct StartupLook {
    pub sheet: &'static desktop_style::SheetEntry,
    pub dark: bool,
}

impl StartupLook {
    fn resolve(style: DesktopStyle, saved: Option<(String, bool)>, makepad_os: bool) -> Self {
        if let Some((id, dark)) = saved {
            if let Some(sheet) = desktop_style::find(&id) {
                return Self { sheet: sheet.light().with_appearance(dark), dark };
            }
        }
        let dark = makepad_os && style == DesktopStyle::Macos;
        Self { sheet: style.sheet(dark), dark }
    }
}

#[derive(Clone)]
pub struct WmBuild {
    /// The app crates linked into this binary as modules, hostable
    /// in-process (libs/app_module).
    pub modules: Vec<&'static dyn AppModule>,
    /// Every app is a module: no client hub, no warm pool, no cargo
    /// launches — the all-in-one. A desktop build hosts processes too.
    pub modules_only: bool,
    /// The style the desk comes up in.
    pub style: DesktopStyle,
    /// The assistant's widget families (`makepad_app_aichat::script_mod`), when
    /// the pane seats the assistant in-process.
    pub assistant: Option<fn(&mut ScriptVm)>,
    /// The window's title.
    pub title: String,
}

impl Default for WmBuild {
    /// The desktop window manager: processes, no linked modules, the
    /// macOS desk, the assistant as a child process.
    fn default() -> Self {
        WmBuild {
            modules: Vec::new(),
            modules_only: false,
            style: DesktopStyle::Macos,
            assistant: None,
            title: "makepad-wm".to_string(),
        }
    }
}

impl WmBuild {
    /// Resolve once before widget construction so the desktop, clients and
    /// browser all start with the same appearance.
    pub(crate) fn startup_look(&self, cx: &mut Cx) -> StartupLook {
        if let Some(look) = cx.get_global_ref::<StartupLook>() { return *look; }
        let saved = if self.style.mobile() { None } else { crate::host::load_desktop_look() };
        let look = StartupLook::resolve(self.style, saved, cfg!(makepad_os));
        cx.set_global(look);
        look
    }

    /// The build the binary set on `Cx` before startup, or the default
    /// desktop when it set none.
    pub fn from_cx(cx: &mut Cx) -> WmBuild {
        if cx.has_global::<WmBuild>() {
            cx.get_global::<WmBuild>().clone()
        } else {
            WmBuild::default()
        }
    }

    pub fn module(&self, id: &str) -> Option<&'static dyn AppModule> {
        self.modules.iter().copied().find(|m| m.id() == id)
    }

    pub fn linked_ids(&self) -> Vec<&'static str> {
        self.modules.iter().map(|m| m.id()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makepad_os_defaults_to_macos_dark_and_respects_saved_appearance() {
        let style = DesktopStyle::Macos;
        assert_eq!(StartupLook::resolve(style, None, true).sheet.id, "macos-dark");
        assert_eq!(StartupLook::resolve(style, None, false).sheet.id, "macos");
        let light = StartupLook::resolve(style, Some(("macos".into(), false)), true);
        assert_eq!(light.sheet.id, "macos");
        assert!(!light.dark);
        let saved = StartupLook::resolve(style, Some((DesktopStyle::Windows.id().into(), true)), true);
        assert_eq!(saved.sheet.family, DesktopStyle::Windows);
        assert!(saved.dark);
        assert_eq!(StartupLook::resolve(style, Some(("missing".into(), false)), true).sheet.id, "macos-dark");
        assert!(!StartupLook::resolve(DesktopStyle::Ios, None, true).dark);
    }

    #[test]
    fn the_default_build_is_the_desktop_and_cx_carries_a_binary_s_choice() {
        let d = WmBuild::default();
        assert!(d.modules.is_empty() && !d.modules_only && d.assistant.is_none());
        assert_eq!(d.style, DesktopStyle::Macos);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        assert_eq!(WmBuild::from_cx(&mut cx).title, "makepad-wm");
        cx.set_global(WmBuild { modules_only: true, style: DesktopStyle::Ios, title: "all".into(), ..Default::default() });
        let b = WmBuild::from_cx(&mut cx);
        assert!(b.modules_only && b.style == DesktopStyle::Ios && b.title == "all");
        assert!(b.module("sheets").is_none() && b.linked_ids().is_empty());
    }
}
