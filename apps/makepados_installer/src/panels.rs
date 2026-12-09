//! The installer's one screen: the Splash layout of `InstallerShell` and the
//! `AppView` helpers that write it from the state (`app_view.rs`).
//!
//! The main flow is one calm screen in three states (Setup, Installing,
//! Done); the USB-C Console and Uninstall are back-navigable sub-views
//! reached from quiet footer links, so no developer detail shows by default.
//!
//! Palette: canvas #0d131c, card #151e2b with a #243144 border, mint
//! #b8e8d6 / #8fe2bf on ink #102820, amber #2d2418 / #f2bd8a, command
//! wells #0a0f16 in the theme's code face.

use crate::apfs_bar::ApfsBarView;
use crate::app_view::{group_id, short_hash, AppView, CopyButton, Removal, Screen, CONSOLE_SHOWN, MACOS_HEADROOM_GIB};
use crate::qr_view::QrCodeView;
use crate::target::InstallerTarget;
use crate::worker::dedicated_store_gib;
use makepad_os_apple_installer::{
    check_volume_name, classify_container, ApfsContainer, BootOutcome, ContainerKind, ExistingEmptyStub, Stage1PingInfo,
    StubMode, VerifiedPayload, DEFAULT_STUB_CONTAINER_GIB, STORE_NAME,
};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let Ink = Label{padding: 0 draw_text.color: #dce5ef draw_text.text_style.font_size: 10.5}
    let Muted = Ink{draw_text.color: #8493a8 draw_text.text_style.font_size: 9.5}
    let Caps = Ink{draw_text.color: #8fe2bf draw_text.text_style.font_size: 8.5}
    let Body = Ink{width: Fill draw_text.wrap: Words}
    let Title = Ink{draw_text.color: #f1f6fb draw_text.text_style.font_size: 15}
    let Code = Label{
        width: Fill padding: 0
        draw_text.color: #cfe9de draw_text.wrap: Words
        draw_text.text_style: theme.font_code{font_size: 10}
    }
    let Card = RoundedView{
        width: Fill height: Fit flow: Down spacing: 12 padding: 18
        draw_bg.color: #151e2b draw_bg.border_radius: 12
        draw_bg.border_size: 1.0 draw_bg.border_color: #243144
    }
    let Well = RoundedView{
        width: Fill height: Fit flow: Down spacing: 4 padding: Inset{top: 10 right: 14 bottom: 10 left: 14}
        draw_bg.color: #0a0f16 draw_bg.border_radius: 7
        draw_bg.border_size: 1.0 draw_bg.border_color: #1c2738
    }
    let Row = View{width: Fill height: Fit flow: Right spacing: 10 align: Align{y: 0.5}}
    let Spacer = View{width: Fill height: 1}
    let Key = Ink{width: 150 draw_text.color: #a5b6ca}
    let Badge = RoundedView{
        width: Fit height: Fit padding: Inset{top: 4 right: 10 bottom: 4 left: 10} align: Align{y: 0.5}
        draw_bg.color: #14332c draw_bg.border_radius: 10
        text := Ink{draw_text.color: #8fe2bf draw_text.text_style.font_size: 9}
    }
    let AmberBadge = Badge{
        draw_bg.color: #2d2418
        text.draw_text.color: #f2bd8a
    }
    let MintButton = ButtonFlat{
        height: 38 padding: Inset{left: 20 right: 20}
        draw_bg +: {color: #b8e8d6 color_hover: #d2f5e7 color_down: #97cdb9 color_focus: #b8e8d6 border_size: 0 border_radius: 8}
        draw_text +: {color: #102820 color_hover: #102820 color_down: #102820 color_focus: #102820}
    }
    let SmallButton = Button{height: 30}
    let Link = ButtonFlatter{height: 30 padding: Inset{left: 6 right: 6} draw_text +: {color: #8493a8 color_hover: #dce5ef}}
    let MintLink = Link{draw_text +: {color: #8fe2bf color_hover: #b8e8d6}}
    let MintProgress = ProgressBar{height: 6 draw_bg +: {color_primary: #8fe2bf track_color: #243144}}
    let SpaceSlider = SliderMinimal{
        width: Fill height: 12 margin: 0
        min: 0.0 max: 1.0 step: 0.0 default: 0.5 text: ""
        text_input +: {visible: false}
        draw_bg +: {
            offset_y: 0.0
            slider_height: 5.0
            color: #243144 color_hover: #2c3b52 color_drag: #2c3b52
            val_color: #8fe2bf val_color_hover: #b8e8d6 val_color_focus: #8fe2bf val_color_drag: #b8e8d6
            handle_color: #f1f6fb handle_color_hover: #ffffff handle_color_focus: #ffffff handle_color_drag: #ffffff
            border_radius: 6.0
        }
    }
    let Step = View{
        width: Fill height: Fit flow: Right spacing: 12
        RoundedView{width: 24 height: 24 align: Center draw_bg.color: #b8e8d6 draw_bg.border_radius: 12
            num := Ink{draw_text.color: #102820 draw_text.text_style.font_size: 10}
        }
        View{width: Fill height: Fit flow: Down spacing: 3 margin: Inset{top: 3}
            head := Body{draw_text.color: #f1f6fb}
            text := Body{draw_text.color: #8493a8 draw_text.text_style.font_size: 9.5}
        }
    }

    mod.widgets.SetupView = View{
        width: Fill height: Fill flow: Down spacing: 14
        Card{apfs_bar := ApfsBarView{}}
        Card{
            space_slider_row := Row{
                Key{text: "Space for MakepadOS"}
                size_min := Muted{width: Fit text: "16 GiB"}
                size_slider := SpaceSlider{}
                size_max := Muted{width: Fit text: "128 GiB"}
                RoundedView{
                    width: 78 height: 30 align: Center draw_bg.color: #16332a draw_bg.border_radius: 8
                    size_value := Ink{text: "64 GiB" draw_text.color: #9fe0c4 draw_text.text_style.font_size: 11}
                }
            }
            space_ready_row := Row{
                visible: false
                Key{text: "Space for MakepadOS"}
                space_ready_badge := Badge{text.text: "Partitions ready"}
            }
            View{width: Fill height: Fit padding: Inset{left: 160}
                space_note := Muted{width: Fill draw_text.wrap: Words text: ""}
            }
            Row{
                Key{text: "Volume name"}
                volume_name := TextInput{width: 220 height: 32 text: "MakepadOS"}
                name_error := Muted{width: Fill draw_text.color: #f2bd8a text: ""}
            }
            Row{
                Key{text: "Stage-1"}
                pay_ok := Badge{visible: false}
                pay_missing := AmberBadge{visible: false text.text: "Stage-1 not found"}
                change := MintLink{text: "Change…"}
            }
            advanced := View{
                visible: false width: Fill height: Fit flow: Down spacing: 8 padding: Inset{left: 160}
                Row{
                    payload_dir := TextInput{width: Fill height: 30 empty_text: "Folder with makepad-stage1.bin"}
                    auto_find := SmallButton{text: "Find"}
                }
                Row{
                    Muted{text: "Boot stub"}
                    stub_mode := DropDown{width: 300 height: 30 labels: ["Dedicated 4 GiB boot stub (recommended)" "Existing ready stub volume" "Fast local stub volume (~30 s)" "Official Apple Recovery stub"]}
                }
                pay_detail := Code{text: "" draw_text.color: #8493a8 draw_text.text_style: theme.font_code{font_size: 8.5}}
            }
            password_row := Row{
                visible: false
                Key{text: "Mac password"}
                admin_password := TextInput{width: 220 height: 32 is_password: true empty_text: "Password"}
                password_note := Muted{width: Fill text: "For the Startup Security step · never stored"}
            }
        }
    }

    mod.widgets.InstallingView = View{
        width: Fill height: Fill flow: Down align: Align{x: 0.5 y: 0.35}
        Card{
            width: 560
            phase := Title{text: "Starting…"}
            Row{progress := MintProgress{width: Fill value: 0.0} percent := Muted{width: 40 text: "0%"}}
            phase_detail := Muted{width: Fill draw_text.wrap: Words text: ""}
            install_note := Body{text: "" draw_text.color: #f2bd8a draw_text.text_style.font_size: 9.5}
            Row{details := Link{text: "Show details"} Spacer{} cancel := SmallButton{text: "Cancel"}}
            log_well := Well{
                visible: false height: 200
                install_scroll := ScrollYView{width: Fill height: Fill scroll_bars +: {auto_tail: true}
                    install_log := Code{text: "" draw_text.color: #9fb3c8 draw_text.text_style: theme.font_code{font_size: 8.5}}
                }
            }
        }
    }

    mod.widgets.DoneView = View{
        width: Fill height: Fill flow: Down spacing: 14
        Card{
            flow: Right spacing: 22
            View{width: Fill height: Fit flow: Down spacing: 14
                done_title := Title{text: "MakepadOS is ready to switch on"}
                step1 := Step{}
                step2 := Step{}
                command_block := View{width: Fill height: Fit flow: Down spacing: 4 padding: Inset{left: 36}
                    Row{
                        Well{width: Fill cmd := Code{text: "" draw_text.color: #b8e8d6 draw_text.text_style: theme.font_code{font_size: 15}}}
                        copy_cmd := MintButton{text: "Copy" width: 92}
                    }
                    exact_hint := Code{visible: false text: "" draw_text.color: #8493a8 draw_text.text_style: theme.font_code{font_size: 8.5}}
                }
                step3 := Step{}
            }
            View{width: 172 height: Fit flow: Down spacing: 8 align: Align{x: 0.5}
                qr := QrCodeView{width: 168 height: 168}
                Muted{text: "Scan to take the steps along"}
            }
        }
        Row{
            fallback := CheckBox{
                text: "Having trouble? Use the Mach-O fallback"
                draw_bg +: {border_size: 1.0 border_color: #6f8299 border_color_hover: #95a8bf border_color_focus: #95a8bf}
            }
            Spacer{}
            open_console := SmallButton{text: "Open USB-C Console" height: 38}
            done_back := MintButton{text: "Done" width: 110}
        }
    }

    mod.widgets.ConsoleView = View{
        width: Fill height: Fill flow: Down spacing: 12
        Row{
            console_back := Link{text: "‹ Back"}
            Title{text: "USB-C Console"}
            Spacer{}
            lamp_off := RoundedView{width: 9 height: 9 draw_bg.color: #f2bd8a draw_bg.border_radius: 4.5}
            lamp_on := RoundedView{visible: false width: 9 height: 9 draw_bg.color: #8fe2bf draw_bg.border_radius: 4.5}
            usb_status := Muted{text: "Waiting for the USB-C (DFU) cable…"}
        }
        Card{
            spacing: 10 padding: 14
            Row{
                usb_port := DropDown{width: Fill height: 30 labels: ["Looking for ports…"]}
                usb_connect := SmallButton{text: "Connect"}
                usb_ping := SmallButton{text: "Ping"}
                usb_reboot := SmallButton{text: "Reboot"}
            }
            Row{
                pull_adt := SmallButton{text: "Pull ADT"}
                export_fdt := SmallButton{text: "Export FDT" enabled: false}
                hotload := SmallButton{text: "Hotload Kernel"}
                hotload_progress := MintProgress{width: Fill value: 0.0}
            }
            device_line := Code{text: "" draw_text.color: #a5b6ca draw_text.text_style: theme.font_code{font_size: 8.5}}
        }
        Card{
            height: Fill spacing: 8 padding: 14
            Row{Caps{text: "LIVE CONSOLE"} Spacer{} copy_log := Link{text: "Copy"} clear_log := Link{text: "Clear"}}
            Well{height: Fill
                console_scroll := ScrollYView{width: Fill height: Fill scroll_bars +: {auto_tail: true}
                    console := Code{text: "" draw_text.color: #9fe0c4 draw_text.text_style: theme.font_code{font_size: 9}}
                }
            }
        }
    }

    mod.widgets.UninstallView = View{
        width: Fill height: Fill flow: Down spacing: 12
        Row{uninstall_back := Link{text: "‹ Back"} Title{text: "Uninstall MakepadOS"}}
        Card{
            Body{text: "Only MakepadOS boot stubs and volume groups are listed: Macintosh HD can never be chosen." draw_text.color: #a5b6ca draw_text.text_style.font_size: 9.5}
            rb_target := DropDown{width: Fill height: 32 labels: ["No MakepadOS volume found"]}
            rb_boot_warning := Body{visible: false text: "" draw_text.color: #f2bd8a draw_text.text_style.font_size: 9.5}
            rb_cmd_head := Muted{width: Fill draw_text.wrap: Words text: "Remove it yourself in Terminal:"}
            rb_cmd_row := Row{Well{width: Fill rb_cmd := Code{text: ""}} copy_diskutil := SmallButton{text: "Copy" width: 92}}
            Muted{text: "Or remove it here: type the volume name and confirm."}
            Row{
                rb_confirm := TextInput{width: 220 height: 32 empty_text: "Volume name"}
                rb_check := CheckBox{text: "Delete this volume group and everything in it"}
            }
            Row{
                rb_status := Body{text: "" draw_text.color: #a5b6ca draw_text.text_style.font_size: 9.5}
                rb_run := ButtonFlat{
                    text: "Remove" width: 150 height: 34
                    draw_bg +: {color: #5a3328 color_hover: #6e3e30 color_down: #4a2a21 color_focus: #5a3328 border_size: 0 border_radius: 8}
                    draw_text +: {color: #ffd9c7 color_hover: #ffd9c7 color_down: #ffd9c7 color_focus: #ffd9c7}
                }
            }
        }
    }

    mod.widgets.InstallerShell = View{
        width: Fill height: Fill flow: Down spacing: 16 padding: Inset{top: 22 right: 24 bottom: 18 left: 24}
        Row{
            spacing: 14
            RoundedView{
                width: 44 height: 44 align: Center draw_bg.color: #b8e8d6 draw_bg.border_radius: 11
                Ink{text: "↗" draw_text.color: #102820 draw_text.text_style.font_size: 20}
            }
            View{width: Fill height: Fit flow: Down spacing: 5
                Ink{text: "Install MakepadOS" draw_text.color: #f1f6fb draw_text.text_style.font_size: 22}
                host_line := Muted{text: "Looking at this Mac…"}
            }
            dry_pill := Badge{visible: false text.text: "Dry Run — no disk changes"}
        }
        target_bar := TargetSwitcher{}
        setup := SetupView{}
        installing := InstallingView{visible: false}
        done := DoneView{visible: false}
        console_view := ConsoleView{visible: false}
        uninstall_view := UninstallView{visible: false}
        rigol_view := RigolPanel{visible: false}
        x86_view := X86Panel{visible: false}
        footer := Row{
            console_link := Link{text: "USB-C Console"}
            uninstall_link := Link{text: "Uninstall"}
            status := Muted{width: Fill draw_text.wrap: Words text: ""}
            primary := MintButton{text: "Test Install (Dry Run)"}
        }
    }
}

/// Writes the screen's widgets from the installer state.
pub(crate) fn done_steps(mode: StubMode, volume: &str) -> [(&'static str, String, String); 3] {
    let shutdown = "Shut down this Mac (not Restart)";
    let options = "Wait 5 s, hold the Power button → Options";
    let last = match mode {
        StubMode::DedicatedStubLocal | StubMode::DedicatedStubIpsw => (
            "3",
            "MakepadOS boots automatically (3…2…1)".into(),
            "go.sh verifies the policy and reboots into Stage-1. Hold Power at startup to choose macOS, or plug in the DFU USB-C cable for Console / Hotload.".into(),
        ),
        StubMode::ExistingStub | StubMode::LocalHostClone | StubMode::IpswRangeFetch => (
            "3",
            format!("Boot {volume}"),
            format!("If {volume} is already your Startup Disk, go.sh reboots straight into Stage-1; otherwise shut down, hold Power and pick {volume}."),
        ),
        StubMode::GuidedRecovery => return [
            ("1", shutdown.into(), format!("{options}.")),
            ("2", format!("Reinstall macOS onto {volume}"), "Creates the volume's LocalPolicy in Preboot.".into()),
            ("3", "Return here and choose Existing Stub".into(), "Then stage Stage-1 and run go.sh in Recovery Terminal.".into()),
        ],
    };
    [
        ("1", shutdown.into(), format!("{options} → Utilities › Terminal.")),
        ("2", "Type this one line and enter your Mac admin user name and password".into(), String::new()),
        last,
    ]
}

pub(crate) fn format_ping_log(p: &Stage1PingInfo) -> String {
    format!(
        "[companion] ping: chip=0x{:04x} · EL{} · MMU {} · hotload {} · AP WDT {} · epoch {}\n",
        p.raw_detail >> 16,
        p.current_el,
        if p.mmu_on { "on" } else { "off" },
        if p.hotload_ready { "ready" } else { "off" },
        if p.ap_wdt_ok { "disarmed" } else { "armed" },
        p.boot_epoch,
    )
}

pub(crate) fn format_ping_status(label: &str, p: &Stage1PingInfo) -> String {
    let wdt = if p.ap_wdt_ok {
        " · AP WDT ok"
    } else if p.raw_detail & (1 << 4) != 0 {
        " · AP WDT armed"
    } else {
        ""
    };
    format!(
        "{label} · EL{} · MMU {}{}{wdt}",
        p.current_el,
        if p.mmu_on { "on" } else { "off" },
        if p.hotload_ready { " · hotload ready" } else { "" },
    )
}

impl AppView {
    pub(crate) fn select_blessed_stub(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        if self.is_dedicated() {
            if let Some(stub) = &self.blessed_stub {
                if self.volume_name != stub.stub_name {
                    self.volume_name.clone_from(&stub.stub_name);
                    ui.text_input(cx, ids!(volume_name)).set_text(cx, &self.volume_name);
                }
            }
        }
    }

    pub(crate) fn updating_stub(&self) -> bool {
        self.is_dedicated() && self.blessed_stub.as_ref().is_some_and(|s| s.stub_name == self.volume_name)
    }

    pub(crate) fn existing_empty_stub_info(&self) -> Option<&ExistingEmptyStub> {
        self.existing_stub.as_ref().filter(|s| s.stub_name == self.volume_name)
    }

    fn empty_stub_container(&self) -> Option<&ApfsContainer> {
        let h = self.host.as_ref()?;
        h.containers.iter().find(|c| {
            c.reference != h.boot_volume.container
                && c.ceiling <= (16 << 30)
                && c.volumes.len() == 1
                && c.volumes[0].name == self.volume_name
                && c.volumes[0].roles.is_empty()
                && c.volumes[0].used < (32 << 20)
                && !c.volumes[0].encrypted
        })
    }

    pub(crate) fn existing_empty_stub(&self) -> bool {
        self.existing_empty_stub_info().is_some() || self.empty_stub_container().is_some()
    }

    pub(crate) fn allocated_bytes(&self) -> u64 {
        if !self.is_dedicated() {
            return 0;
        }
        if let Some(s) = self.blessed_stub.as_ref().filter(|_| self.updating_stub()) { return s.stub_bytes + s.store_bytes; }
        self.existing_empty_stub_info()
            .map(|s| s.stub_bytes.saturating_add(s.store_bytes))
            .or_else(|| self.empty_stub_container().map(|c| c.ceiling))
            .unwrap_or(0)
    }

    pub(crate) fn render_header(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        if self.rigol.target != InstallerTarget::AppleSilicon {
            ui.label(cx, ids!(host_line)).set_text(cx, self.rigol.target.subtitle());
            let dry = self.rigol.target == InstallerTarget::RigolDho && self.rigol.dry_run;
            ui.widget(cx, ids!(dry_pill)).set_visible(cx, dry);
            ui.label(cx, ids!(dry_pill.text)).set_text(cx, "Dry Run — nothing written or sent");
            return;
        }
        let line = match &self.host {
            None => "Looking at this Mac…".to_string(),
            Some(h) => format!(
                "{} ({}) · {} GiB free · Macintosh HD stays untouched{}",
                h.cpu_brand,
                h.model,
                self.free_gib(),
                if h.supported_apple_silicon { "" } else { " · not a supported Apple Silicon Mac" }
            ),
        };
        ui.label(cx, ids!(host_line)).set_text(cx, &line);
        ui.widget(cx, ids!(dry_pill)).set_visible(cx, self.simulated);
        if self.simulated {
            ui.label(cx, ids!(dry_pill.text)).set_text(cx, "Dry Run — no disk changes");
        }
    }

    pub(crate) fn render_setup(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let updating = self.updating_stub();
        let resuming = self.is_dedicated() && self.existing_empty_stub();
        ui.widget(cx, ids!(space_slider_row)).set_visible(cx, !(resuming || updating));
        ui.widget(cx, ids!(space_ready_row)).set_visible(cx, resuming || updating);
        ui.text_input(cx, ids!(volume_name)).set_is_read_only(cx, resuming || updating);
        if updating {
            ui.label(cx, ids!(space_ready_badge.text)).set_text(cx, "Configured boot stub");
        } else if resuming {
            let badge = match self.existing_empty_stub_info() {
                Some(s) if s.store_bytes > 0 => {
                    let stub_g = (s.stub_bytes + (1 << 29)) >> 30;
                    let store_g = (s.store_bytes + (1 << 29)) >> 30;
                    format!("{} GiB ready ({stub_g} GiB boot + {store_g} GiB Store)", stub_g + store_g)
                }
                Some(s) => format!("{} GiB boot stub ready", (s.stub_bytes + (1 << 29)) >> 30),
                None => "Existing partition ready".into(),
            };
            ui.label(cx, ids!(space_ready_badge.text)).set_text(cx, &badge);
        } else {
            let (lo, hi) = self.space_bounds_gib();
            let norm = if hi > lo {
                ((self.data_store_gib.clamp(lo, hi) - lo) as f64) / ((hi - lo) as f64)
            } else {
                0.0
            };
            ui.slider(cx, ids!(size_slider)).set_value(cx, norm);
            ui.widget(cx, ids!(size_slider)).set_disabled(cx, hi <= lo || self.is_busy());
            ui.label(cx, ids!(size_min)).set_text(cx, &if hi > 0 { format!("{lo} GiB") } else { "—".into() });
            ui.label(cx, ids!(size_max)).set_text(cx, &if hi > 0 { format!("{hi} GiB") } else { "—".into() });
            ui.label(cx, ids!(size_value)).set_text(
                cx,
                &if self.data_store_gib > 0 { format!("{} GiB", self.data_store_gib) } else { "—".into() },
            );
        }
        if let Some(mut bar) = ui.widget(cx, ids!(apfs_bar)).borrow_mut::<ApfsBarView>() {
            bar.set_allocated(cx, self.allocated_bytes());
            bar.set_planned(cx, self.planned_bytes());
        }
        let stub = crate::app_view::mode_min_gib(self.mode());
        let note = match &self.host {
            None => "Waiting for the scan of the internal disk…".to_string(),
            Some(_) if updating => "Refreshes Stage-1 on System and Data. Macintosh HD, Preboot, Recovery and LocalPolicy stay untouched.".into(),
            Some(_) if resuming => {
                "Already carved on this Mac — Macintosh HD will NOT be resized (~15 s to finish setup).".into()
            }
            Some(_) if self.is_dedicated() && self.limits.is_none() => "Measuring how far Macintosh HD can shrink…".into(),
            Some(_) if self.is_dedicated() && self.space_fits(self.data_store_gib) => {
                let left = self.free_gib().saturating_sub(self.data_store_gib.max(stub));
                match dedicated_store_gib(self.data_store_gib) {
                    0 => format!("A {DEFAULT_STUB_CONTAINER_GIB} GiB boot stub only · macOS keeps {left} GiB free"),
                    store => format!(
                        "A {DEFAULT_STUB_CONTAINER_GIB} GiB boot stub + {store} GiB {STORE_NAME} · macOS keeps {left} GiB free"
                    ),
                }
            }
            Some(_) if self.data_store_gib == 0 || self.is_dedicated() => {
                format!("Not enough free space for MakepadOS storage: macOS keeps at least {MACOS_HEADROOM_GIB} GiB free.")
            }
            Some(_) => {
                let left = self.free_gib().saturating_sub(self.data_store_gib.max(stub));
                if self.mode() == StubMode::ExistingStub {
                    format!("Uses the boot stub already on {} · macOS keeps {left} GiB free", self.volume_name)
                } else {
                    format!("Includes a {stub} GiB boot stub + dedicated MakepadOS storage · macOS keeps {left} GiB free")
                }
            }
        };
        ui.label(cx, ids!(space_note)).set_text(cx, &note);
        let name_error = check_volume_name(&self.volume_name).err().map(|e| e.to_string()).unwrap_or_default();
        ui.label(cx, ids!(name_error)).set_text(cx, &name_error);
        let raw = self.payloads.raw.as_ref();
        ui.widget(cx, ids!(pay_ok)).set_visible(cx, raw.is_some());
        ui.widget(cx, ids!(pay_missing)).set_visible(cx, raw.is_none() && self.discovered);
        if let Some(p) = raw {
            let text = format!("Stage-1 ready ({:.0} KiB, verified)", p.len as f64 / 1024.0);
            ui.label(cx, ids!(pay_ok.text)).set_text(cx, &text);
        }
        let advanced = self.advanced || (self.discovered && raw.is_none());
        ui.widget(cx, ids!(advanced)).set_visible(cx, advanced);
        ui.button(cx, ids!(change)).set_text(cx, if self.advanced { "Hide" } else { "Change…" });
        if advanced {
            ui.drop_down(cx, ids!(stub_mode)).set_selected_item(cx, self.stub_choice);
            ui.button(cx, ids!(auto_find)).set_enabled(cx, !self.is_busy());
            let row = |name: &str, p: Option<&VerifiedPayload>| match p {
                Some(p) => format!("{name}: {} · sha256 {}…", p.path.display(), short_hash(p)),
                None => format!("{name}: not found"),
            };
            let mut detail = vec![
                row("stage-1", raw),
                row("mach-o fallback", self.payloads.macho.as_ref()),
                row("kernel", self.payloads.kernel.as_ref()),
            ];
            detail.extend(self.payloads.notes.iter().cloned());
            ui.label(cx, ids!(pay_detail)).set_text(cx, &detail.join("\n"));
        }
        // Only a live install of the dedicated stub blesses it: the password
        // row never shows in Dry Run.
        let password = !self.simulated && self.is_dedicated() && !updating;
        ui.widget(cx, ids!(password_row)).set_visible(cx, password);
        if password {
            let note = if self.admin_user.is_empty() {
                "For the Startup Security step · never stored".to_string()
            } else {
                format!("For {} · Startup Security step · never stored", self.admin_user)
            };
            ui.label(cx, ids!(password_note)).set_text(cx, &note);
        }
        let status = if self.status.is_empty() { self.blocker().unwrap_or_default() } else { self.status.clone() };
        ui.label(cx, ids!(status)).set_text(cx, &status);
        let cta = if updating {
            "Update Stage-1 (~5 s)"
        } else if self.simulated {
            "Test Install (Dry Run)"
        } else if resuming {
            "Finish Setup (~15 s)"
        } else {
            "Install MakepadOS"
        };
        ui.button(cx, ids!(primary)).set_text(cx, cta);
        ui.button(cx, ids!(primary)).set_enabled(cx, self.blocker().is_none());
    }

    pub(crate) fn render_installing(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let phase = if self.phase.is_empty() { "Starting…" } else { &self.phase };
        ui.label(cx, ids!(phase)).set_text(cx, phase);
        ui.label(cx, ids!(percent)).set_text(cx, &format!("{}%", self.percent));
        ui.progress_bar(cx, ids!(progress)).set_value(cx, self.percent as f64 / 100.0);
        ui.label(cx, ids!(phase_detail)).set_text(cx, &self.phase_detail);
        ui.widget(cx, ids!(phase_detail)).set_visible(cx, self.install_busy && !self.phase_detail.is_empty());
        ui.label(cx, ids!(install_note)).set_text(cx, &self.status);
        ui.button(cx, ids!(cancel)).set_text(
            cx,
            if self.cancelling {
                "Cancelling…"
            } else if self.install_busy {
                "Cancel"
            } else {
                "Back"
            },
        );
        ui.button(cx, ids!(cancel)).set_enabled(cx, !self.cancelling);
        ui.button(cx, ids!(details)).set_text(cx, if self.show_details { "Hide details" } else { "Show details" });
        ui.widget(cx, ids!(log_well)).set_visible(cx, self.show_details);
        if std::mem::take(&mut self.install_log_dirty) {
            let text = self.install_log.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
            ui.label(cx, ids!(install_log)).set_text(cx, &text);
        }
    }

    pub(crate) fn render_done(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let volume = self.activation.as_ref().map_or(self.volume_name.as_str(), |a| a.volume_name.as_str());
        let title = match &self.activation {
            Some(a) if a.simulated => "Dry run finished: here is how you would switch it on".to_string(),
            _ if self.mode() == StubMode::GuidedRecovery => format!("{volume} is ready for macOS Recovery"),
            _ => "MakepadOS is staged: switch it on in Recovery".to_string(),
        };
        ui.label(cx, ids!(done_title)).set_text(cx, &title);
        let paths = [ids!(step1), ids!(step2), ids!(step3)];
        for (path, (num, head, text)) in paths.into_iter().zip(done_steps(self.mode(), volume)) {
            let step = ui.widget(cx, path);
            step.label(cx, ids!(num)).set_text(cx, num);
            step.label(cx, ids!(head)).set_text(cx, &head);
            step.label(cx, ids!(text)).set_text(cx, &text);
            step.widget(cx, ids!(text)).set_visible(cx, !text.is_empty());
        }
        let (short, exact, qr) = self.commands();
        ui.widget(cx, ids!(command_block)).set_visible(cx, !short.is_empty());
        ui.widget(cx, ids!(fallback)).set_visible(cx, !short.is_empty());
        ui.label(cx, ids!(cmd)).set_text(cx, &short);
        // A wildcard command needs exactly one MakepadOS volume to match.
        let several = short.contains('*') && self.host.as_ref().is_some_and(|h| h.candidates.len() > 1);
        ui.widget(cx, ids!(exact_hint)).set_visible(cx, several);
        ui.label(cx, ids!(exact_hint)).set_text(cx, &format!("More than one MakepadOS volume? Type: {exact}"));
        if let Some(mut view) = ui.widget(cx, ids!(qr)).borrow_mut::<QrCodeView>() {
            view.set_payload(cx, &qr);
        }
        ui.check_box(cx, ids!(fallback)).set_active(cx, self.outcome() == BootOutcome::Macho, Animate::No);
        ui.button(cx, ids!(copy_cmd)).set_text(cx, self.copy_label(CopyButton::Command));
    }

    pub(crate) fn render_console(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let labels: Vec<String> = if self.ports.is_empty() {
            vec!["No /dev/cu.usbmodem* ports yet".into()]
        } else {
            self.ports.iter().map(|p| format!("{}  ·  {}", p.label, p.path.display())).collect()
        };
        ui.drop_down(cx, ids!(usb_port)).set_labels(cx, labels);
        ui.drop_down(cx, ids!(usb_port)).set_selected_item(cx, self.port_index);
        let on = self.connected.is_some();
        ui.widget(cx, ids!(lamp_on)).set_visible(cx, on);
        ui.widget(cx, ids!(lamp_off)).set_visible(cx, !on);
        let status = match (&self.connected, self.ports.iter().find(|p| p.is_makepad), &self.ping) {
            (Some(p), _, Some(ping)) => format_ping_status(&p.label, ping),
            (Some(p), _, None) => format!("{} connected", p.label),
            (None, Some(p), _) => format!("{} found · press Connect", p.label),
            (None, None, _) => "Waiting for the USB-C (DFU) cable…".into(),
        };
        ui.label(cx, ids!(usb_status)).set_text(cx, &status);
        ui.button(cx, ids!(usb_connect)).set_text(cx, if on { "Disconnect" } else { "Connect" });
        ui.button(cx, ids!(usb_connect)).set_enabled(cx, (on || !self.ports.is_empty()) && !self.hotload_busy);
        for path in [ids!(usb_ping), ids!(usb_reboot), ids!(pull_adt), ids!(hotload)] {
            ui.button(cx, path).set_enabled(cx, on && !self.hotload_busy);
        }
        ui.button(cx, ids!(export_fdt)).set_enabled(cx, self.adt.is_some());
        ui.button(cx, ids!(copy_log)).set_text(cx, self.copy_label(CopyButton::Log));
        ui.progress_bar(cx, ids!(hotload_progress)).set_value(cx, self.hotload_percent as f64 / 100.0);
        let kernel = self.payloads.kernel.as_ref().map_or("kernel image not found".into(), |k| {
            format!("kernel {:.0} KiB", k.len as f64 / 1024.0)
        });
        let device = [self.adt_text.as_str(), self.hotload_text.as_str(), kernel.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        ui.label(cx, ids!(device_line)).set_text(cx, &device);
        if std::mem::take(&mut self.console_dirty) {
            let skip = self.console.len().saturating_sub(CONSOLE_SHOWN);
            let text = self.console.iter().skip(skip).map(String::as_str).collect::<Vec<_>>().join("\n");
            ui.label(cx, ids!(console)).set_text(cx, &text);
        }
    }

    pub(crate) fn render_uninstall(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let removals = self.removals();
        let labels: Vec<String> = if removals.is_empty() {
            vec!["No MakepadOS volume found".into()]
        } else {
            removals
                .iter()
                .map(|r| match &r.stub_container {
                    Some(_) => format!("{}  ·  boot stub {} + {STORE_NAME}", r.name, r.device),
                    None => format!("{}  ·  {}  ·  {}", r.name, r.device, r.id),
                })
                .collect()
        };
        ui.drop_down(cx, ids!(rb_target)).set_labels(cx, labels);
        ui.drop_down(cx, ids!(rb_target)).set_selected_item(cx, self.rollback_index);
        let target = removals.get(self.rollback_index);
        // Removing a dedicated stub gives the startup disk back to macOS itself.
        let warning = match (target.and_then(|r| r.volume.as_ref()), self.host.as_ref().and_then(|h| h.default_boot_device.as_deref())) {
            (Some(t), Some(boot)) if boot.trim_start_matches("/dev/") == t.system_device => format!(
                "{} is the default startup disk: choose Macintosh HD in System Settings › Startup Disk first.",
                t.volume_name
            ),
            _ => String::new(),
        };
        ui.label(cx, ids!(rb_boot_warning)).set_text(cx, &warning);
        ui.widget(cx, ids!(rb_boot_warning)).set_visible(cx, !warning.is_empty());
        // A boot stub has no one-line Terminal removal: its Store goes and
        // Macintosh HD grows back in the same reviewed step.
        let cmd = self.rollback_command();
        let stub = target.is_some_and(|r| r.stub_container.is_some());
        let head = if stub {
            format!("Remove deletes this boot stub and {STORE_NAME}, then grows Macintosh HD back.")
        } else {
            "Remove it yourself in Terminal:".into()
        };
        ui.label(cx, ids!(rb_cmd_head)).set_text(cx, &head);
        ui.widget(cx, ids!(rb_cmd_row)).set_visible(cx, !stub);
        ui.label(cx, ids!(rb_cmd)).set_text(cx, cmd.as_deref().unwrap_or("Nothing to remove."));
        let has_target = target.is_some();
        ui.button(cx, ids!(copy_diskutil)).set_enabled(cx, cmd.is_some());
        ui.button(cx, ids!(copy_diskutil)).set_text(cx, self.copy_label(CopyButton::Diskutil));
        ui.button(cx, ids!(rb_run)).set_enabled(cx, has_target && !self.is_busy());
        ui.button(cx, ids!(rb_run)).set_text(cx, if self.simulated { "Test Removal" } else { "Remove…" });
        ui.label(cx, ids!(rb_status)).set_text(cx, &self.rollback_text);
    }

    /// What Uninstall can remove: dedicated stub containers first, then
    /// legacy MakepadOS volume groups.
    pub(crate) fn removals(&self) -> Vec<Removal> {
        let Some(h) = &self.host else { return vec![] };
        let stubs = h
            .containers
            .iter()
            .filter(|c| classify_container(c, &h.boot_volume, "Apple_APFS") == ContainerKind::MakepadStub)
            .filter_map(|c| {
                let sys = c.volumes.iter().find(|v| v.roles == ["System"])?;
                Some(Removal {
                    name: sys.name.clone(),
                    device: c.reference.clone(),
                    id: sys.group.clone(),
                    stub_container: Some(c.reference.clone()),
                    volume: None,
                })
            });
        let volumes = h.candidates.iter().map(|t| Removal {
            name: t.volume_name.clone(),
            device: t.system_device.clone(),
            id: group_id(t).into(),
            stub_container: None,
            volume: Some(t.clone()),
        });
        stubs.chain(volumes).collect()
    }

    pub(crate) fn rollback_target(&self) -> Option<Removal> {
        self.removals().into_iter().nth(self.rollback_index)
    }

    /// The Terminal command for a legacy volume group; a stub container and
    /// its Store are removed here, where the resize back is reviewed.
    pub(crate) fn rollback_command(&self) -> Option<String> {
        let t = self.rollback_target()?.volume?;
        Some(if t.group_uuid.is_empty() {
            format!("diskutil apfs deleteVolume {}", t.system_uuid)
        } else {
            format!("diskutil apfs deleteVolumeGroup {}", t.group_uuid)
        })
    }

    fn copy_label(&self, which: CopyButton) -> &'static str {
        if self.copied.is_some_and(|(_, b)| b == which) {
            "Copied!"
        } else {
            "Copy"
        }
    }

    pub(crate) fn render_screens(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let screens = [
            (ids!(setup), Screen::Setup),
            (ids!(installing), Screen::Installing),
            (ids!(done), Screen::Done),
            (ids!(console_view), Screen::Console),
            (ids!(uninstall_view), Screen::Uninstall),
        ];
        // Another target's panel replaces this Mac's screens; their state stays.
        let apple = self.rigol.target == InstallerTarget::AppleSilicon;
        for (path, which) in screens {
            ui.widget(cx, path).set_visible(cx, apple && self.screen == which);
        }
        ui.widget(cx, ids!(footer)).set_visible(cx, apple && self.screen == Screen::Setup);
        self.rigol.render(cx, ui);
        if !apple {
            return;
        }
        match self.screen {
            Screen::Setup => self.render_setup(cx, ui),
            Screen::Installing => self.render_installing(cx, ui),
            Screen::Done => self.render_done(cx, ui),
            Screen::Console => self.render_console(cx, ui),
            Screen::Uninstall => self.render_uninstall(cx, ui),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn done_steps_match_auto_reboot_for_dedicated_and_boot_picker_for_legacy() {
        let volume = "MakepadOS-Boot";
        for mode in [StubMode::DedicatedStubLocal, StubMode::DedicatedStubIpsw] {
            let [first, second, third] = done_steps(mode, volume);
            assert!(first.1.contains("Shut down") && first.2.contains("Terminal"));
            assert!(second.1.contains("admin user name and password"));
            assert!(third.1.contains("automatically") && third.2.contains("Hold Power at startup to choose macOS"));
            assert!(third.2.contains("USB-C") && !third.1.contains("Type reboot"));
        }
        for mode in [StubMode::ExistingStub, StubMode::LocalHostClone, StubMode::IpswRangeFetch] {
            let [_, _, third] = done_steps(mode, volume);
            assert!(third.2.contains("Startup Disk, go.sh reboots") && third.2.contains("pick MakepadOS-Boot"));
        }
        let [_, second, third] = done_steps(StubMode::GuidedRecovery, volume);
        assert_eq!(second.1, "Reinstall macOS onto MakepadOS-Boot");
        assert!(third.1.contains("Existing Stub"));
    }

    #[test]
    fn ping_formatters_report_v11_chip_hotload_and_ap_wdt_state() {
        let ready = Stage1PingInfo {
            raw_detail: 0x8132_003a, current_el: 2, mmu_on: false, ap_wdt_ok: true, hotload_ready: true, boot_epoch: 7,
        };
        assert_eq!(
            format_ping_log(&ready),
            "[companion] ping: chip=0x8132 · EL2 · MMU off · hotload ready · AP WDT disarmed · epoch 7\n"
        );
        assert_eq!(format_ping_status("Stage-1", &ready), "Stage-1 · EL2 · MMU off · hotload ready · AP WDT ok");
        let armed = Stage1PingInfo { raw_detail: 0x8132_001a, ap_wdt_ok: false, ..ready };
        assert!(format_ping_log(&armed).contains("AP WDT armed"));
        assert!(format_ping_status("Stage-1", &armed).contains("AP WDT armed"));
        let legacy = Stage1PingInfo { raw_detail: 2, ..armed };
        assert!(!format_ping_status("Stage-1", &legacy).contains("AP WDT"));
    }
}
