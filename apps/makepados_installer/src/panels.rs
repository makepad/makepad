//! The installer's one screen: the Splash layout of `InstallerShell` and the
//! `AppView` helpers that write it from the state (`app_view.rs`).
//!
//! The main flow is one calm screen in three states (Setup, Installing,
//! Done). Setup shows either the install form or, once MakepadOS is on this
//! Mac, its status with Reboot, Update and Uninstall. Paths, hashes and the
//! boot setup sit in the Advanced drawer, closed by default; the USB-C
//! Console, Uninstall and Startup OS are back-navigable sub-views.
//!
//! Coral marks the installer, mint marks the primary action, and amber calls out missing files.

use crate::apfs_bar::ApfsBarView;
use crate::app_view::{short_hash, AppView, CopyButton, Removal, Screen, CONSOLE_SHOWN};
use crate::qr_view::QrCodeView;
use crate::target::{InstallerTarget, UsbKind};
use makepad_os_apple_installer::{
    check_volume_name, classify_container, ApfsContainer, BootOutcome, ContainerKind, ExistingEmptyStub, Stage1PingInfo,
    StartupDisks, StartupOs, StubMode, VerifiedPayload,
};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let Ink = Label{padding: 0 draw_text.color: #dce5ef draw_text.text_style.font_size: 10.5}
    let Muted = Ink{draw_text.color: #8493a8 draw_text.text_style.font_size: 9.5}
    let Caps = Ink{draw_text.color: #ff977e draw_text.text_style.font_size: 8.5}
    let Body = Ink{width: Fill draw_text.wrap: Words}
    let PairingNotice = Body{
        visible: false draw_text.color: #c3d4e5 draw_text.text_style.font_size: 9.5
        text: "Connect your Bluetooth keyboard, mouse or trackpad first. After administrator approval, macOS Keychain may ask separately for each device’s pairing key."
    }
    let Title = Ink{draw_text.color: #f1f6fb draw_text.text_style.font_size: 15}
    let Code = Label{
        width: Fill padding: 0
        draw_text.color: #cfe9de draw_text.wrap: Words
        draw_text.text_style: theme.font_code{font_size: 10}
    }
    let Card = RoundedView{
        width: Fill height: Fit flow: Down spacing: 12 padding: 18
        draw_bg.color: #192434 draw_bg.border_radius: 12
        draw_bg.border_size: 1.0 draw_bg.border_color: #34445a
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
        draw_bg.color: #15362f draw_bg.border_radius: 12
        draw_bg.border_size: 1.0 draw_bg.border_color: #316150
        text := Ink{draw_text.color: #8fe2bf draw_text.text_style.font_size: 9}
    }
    let AmberBadge = Badge{
        draw_bg.color: #2d2418 draw_bg.border_color: #674a32
        text.draw_text.color: #f2bd8a
    }
    let MintButton = ButtonFlat{
        height: 38 padding: Inset{left: 20 right: 20}
        draw_bg +: {color: #b8e8d6 color_hover: #d2f5e7 color_down: #97cdb9 color_focus: #b8e8d6 border_size: 0 border_radius: 8}
        draw_text +: {color: #102820 color_hover: #102820 color_down: #102820 color_focus: #102820}
    }
    let SmallButton = Button{height: 30}
    let QuietButton = Button{height: 38 padding: Inset{left: 18 right: 18}}
    let DangerButton = ButtonFlat{
        height: 38 padding: Inset{left: 18 right: 18}
        draw_bg +: {color: #5a3328 color_hover: #6e3e30 color_down: #4a2a21 color_focus: #5a3328 border_size: 0 border_radius: 8}
        draw_text +: {color: #ffd9c7 color_hover: #ffd9c7 color_down: #ffd9c7 color_focus: #ffd9c7}
    }
    let Link = ButtonFlatter{height: 30 padding: Inset{left: 6 right: 6} draw_text +: {color: #8493a8 color_hover: #dce5ef}}
    let MintLink = Link{draw_text +: {color: #8fe2bf color_hover: #b8e8d6}}
    let MintProgress = ProgressBar{height: 6 draw_bg +: {color_primary: #8fe2bf track_color: #243144}}
    let Tab = RadioButtonTab{
        height: 32 align: Align{y: 0.5} padding: Inset{top: 0 right: 16 bottom: 0 left: 16}
        label_walk +: {margin: 0.}
        draw_bg +: {
            color: #151e2b color_active: #b8e8d6 border_radius: 8.0
            border_color: #243144 border_color_hover: #35465f border_color_down: #35465f
            border_color_active: #b8e8d6 border_color_focus: #35465f
        }
        draw_text +: {color: #a5b6ca color_active: #102820}
    }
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
        width: Fill height: Fit flow: Right spacing: 12 align: Align{y: 0.5}
        RoundedView{width: 24 height: 24 align: Center draw_bg.color: #b8e8d6 draw_bg.border_radius: 12
            num := Ink{draw_text.color: #102820 draw_text.text_style.font_size: 10}
        }
        View{width: Fill height: Fit flow: Down spacing: 3 margin: Inset{top: 3}
            head := Body{draw_text.color: #f1f6fb}
            text := Body{draw_text.color: #8493a8 draw_text.text_style.font_size: 9.5}
        }
    }

    mod.widgets.SetupView = ScrollYView{
        width: Fill height: Fill flow: Down spacing: 14
        Card{apfs_bar := ApfsBarView{}}
        Card{
            spacing: 16
            installed_head := View{
                visible: false width: Fill height: Fit flow: Down spacing: 8
                Row{
                    RoundedView{width: 10 height: 10 draw_bg.color: #8fe2bf draw_bg.border_radius: 5}
                    Title{text: "MakepadOS is installed"}
                }
                installed_note := Muted{width: Fill draw_text.wrap: Words text: ""}
            }
            payload_row := Row{
                visible: false
                payload_badge := Badge{text.text: "Ready"}
                payload_summary := Body{draw_text.color: #c3d4e5 text: ""}
            }
            space_row := Row{
                Key{text: "MakepadOS space"}
                size_slider := SpaceSlider{}
                RoundedView{
                    width: 78 height: 30 align: Center draw_bg.color: #16332a draw_bg.border_radius: 8
                    size_value := Ink{text: "64 GiB" draw_text.color: #9fe0c4 draw_text.text_style.font_size: 11}
                }
            }
            space_ready_row := Row{
                visible: false
                Key{text: "MakepadOS space"}
                space_ready_badge := Badge{text.text: "Ready"}
            }
            files_row := Row{
                visible: false
                Ink{text: "Installer files needed" draw_text.color: #f2bd8a}
                choose_folder := SmallButton{text: "Choose Folder…"}
            }
            install_pairings := PairingNotice{}
            install_actions := Row{
                status := Muted{width: Fill draw_text.wrap: Words text: ""}
                primary := MintButton{text: "Install MakepadOS"}
            }
            installed_actions := View{
                visible: false width: Fill height: Fit flow: Down spacing: 12
                Row{
                    update_primary := MintButton{visible: false text: "Update"}
                    reboot_makepados := MintButton{text: "Reboot into MakepadOS"}
                    reboot_quiet := QuietButton{visible: false text: "Reboot into MakepadOS"}
                    update := QuietButton{text: "Update"}
                    Spacer{}
                    uninstall_link := DangerButton{text: "Uninstall"}
                }
                Row{
                    sync_keys := MintLink{text: "Sync Bluetooth & Fleet Keys"}
                    sync_pairings := PairingNotice{}
                }
                installed_status := Muted{width: Fill draw_text.wrap: Words text: ""}
            }
        }
        advanced := Card{
            visible: false
            Row{
                Key{text: "Name"}
                volume_name := TextInput{width: 220 height: 32 text: "MakepadOS"}
                name_error := Muted{width: Fill draw_text.color: #f2bd8a text: ""}
            }
            Row{
                Key{text: "Boot setup"}
                stub_mode := DropDown{width: 300 height: 30 labels: ["Own 4 GiB boot volume (recommended)" "Existing boot volume" "Quick local boot volume" "Apple Recovery boot volume"]}
            }
            Row{
                Key{text: "Installer files"}
                payload_dir := TextInput{width: Fill height: 30 empty_text: "Folder"}
                auto_find := SmallButton{text: "Find"}
            }
            pay_detail := Code{text: "" draw_text.color: #8493a8 draw_text.text_style: theme.font_code{font_size: 8.5}}
            Row{
                startup_link := Link{text: "Startup OS…"}
                adv_uninstall := Link{text: "Uninstall…"}
                Spacer{}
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
            progress_pairings := PairingNotice{}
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
            flow: Right spacing: 22 align: Align{y: 0.5}
            View{width: Fill height: Fit flow: Down spacing: 14
                done_title := Title{text: "One last step: switch MakepadOS on"}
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
                Muted{text: "Scan to take along"}
            }
        }
        Row{
            fallback := CheckBox{
                text: "Not starting? Use the fallback boot file"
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
            usb_status := Muted{text: "Waiting for the USB-C cable…"}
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

    mod.widgets.UninstallView = ScrollYView{
        width: Fill height: Fill flow: Down spacing: 14
        Row{uninstall_back := Link{text: "‹ Back"} Title{text: "Uninstall MakepadOS"}}
        Card{
            spacing: 16
            rb_summary := Body{text: ""}
            rb_target := DropDown{visible: false width: Fill height: 32 labels: ["MakepadOS"]}
            rb_boot_warning := Body{visible: false text: "" draw_text.color: #f2bd8a draw_text.text_style.font_size: 9.5}
            rb_confirm_row := Row{
                rb_confirm := TextInput{width: 220 height: 32 empty_text: "Type its name to confirm"}
                rb_check := CheckBox{
                    text: "Delete everything in it"
                    draw_bg +: {border_size: 1.0 border_color: #6f8299 border_color_hover: #95a8bf border_color_focus: #95a8bf}
                }
                Spacer{}
                rb_run := DangerButton{text: "Uninstall"}
            }
            rb_status := Muted{width: Fill draw_text.wrap: Words text: ""}
        }
        Row{rb_details := Link{text: "Details ▸"} Spacer{}}
        rb_detail := Card{
            visible: false
            Muted{text: "Or remove it yourself in Terminal"}
            Row{Well{width: Fill rb_cmd := Code{text: ""}} copy_diskutil := SmallButton{text: "Copy" width: 92}}
        }
    }

    mod.widgets.StartupView = ScrollYView{
        width: Fill height: Fill flow: Down spacing: 14
        Row{startup_back := Link{text: "‹ Back"} Title{text: "Startup OS"}}
        Card{
            spacing: 16
            Row{
                Key{text: "Starts by default"}
                startup_current := Badge{text.text: "Unknown"}
            }
            Row{
                Key{text: "Boot into"}
                RoundedView{
                    width: Fit height: Fit flow: Right spacing: 6 padding: 5 align: Align{y: 0.5}
                    draw_bg.color: #101823 draw_bg.border_radius: 11
                    draw_bg.border_size: 1.0 draw_bg.border_color: #34445a
                    startup_macos := Tab{text: "macOS"}
                    startup_makepados := Tab{text: "MakepadOS" animator +: {active: {default: @on}}}
                }
                startup_next_only := CheckBox{
                    text: "Next boot only"
                    draw_bg +: {border_size: 1.0 border_color: #6f8299 border_color_hover: #95a8bf border_color_focus: #95a8bf}
                }
            }
            Row{
                startup_status := Muted{width: Fill draw_text.wrap: Words text: ""}
                startup_set_default := QuietButton{text: "Set as Default"}
                startup_reboot := MintButton{text: "Reboot into MakepadOS"}
            }
        }
        Row{startup_details := Link{text: "Details ▸"} Spacer{}}
        startup_commands := Card{
            visible: false
            Muted{text: "Runs after one administrator prompt"}
            Well{startup_preview := Code{text: "" draw_text.color: #b8e8d6 draw_text.text_style: theme.font_code{font_size: 9}}}
        }
    }

    let VmField = TextInput{width: Fill height: 32}
    let VmKey = Key{width: 108}
    mod.widgets.VmImagePanel = View{
        width: Fill height: Fill flow: Down spacing: 12
        vm_form := ScrollYView{
            width: Fill height: Fill flow: Down spacing: 14
            Card{
                Row{
                    Title{text: "Build an image"}
                    Spacer{}
                    vm_arch := DropDown{width: 118 height: 32 labels: ["x86_64" "aarch64"]}
                    vm_app := DropDown{width: 146 height: 32 labels: ["Desktop WM" "Rigol DSO"]}
                }
                Row{
                    VmKey{text: "Kernel"}
                    vm_kernel := VmField{empty_text: "Kernel ELF or arm64 Image"}
                    vm_kernel_pick := SmallButton{text: "Choose…"}
                }
                Row{
                    vm_options := MintLink{text: "Boot files ▸"}
                    Spacer{}
                    vm_prewarm := CheckBox{text: "Prewarm Relax cache"}
                }
                vm_files := View{
                    visible: false width: Fill height: Fit flow: Down spacing: 8
                    Row{VmKey{text: "Relax host"} vm_jit := VmField{empty_text: "makepad-jit.elf"}}
                    Row{VmKey{text: "Standard library"} vm_std := VmField{empty_text: "std.bundle"}}
                    Row{VmKey{text: "Source pack"} vm_git := VmField{empty_text: "git.pack"}}
                    Row{VmKey{text: "Commercial"} vm_commercial := VmField{empty_text: "commercial.pack"}}
                    Row{VmKey{text: "Relax cache"} vm_cache := VmField{empty_text: "Prebuilt jit-cache.pack"}}
                    Row{VmKey{text: "UEFI loader"} vm_loader := VmField{empty_text: "BOOTX64.EFI or BOOTAA64.EFI for USB"}}
                    Row{VmKey{text: "Signature"} vm_sig := VmField{empty_text: "Detached kernel signature"}}
                }
            }
            Card{
                Row{
                    Title{text: "Disk image"}
                    Spacer{}
                    vm_open := SmallButton{text: "Open existing…"}
                    vm_save := SmallButton{text: "Save as…"}
                }
                vm_path := VmField{empty_text: "Path to a .mkpos.img file"}
                Row{
                    vm_make := MintButton{width: Fill text: "Make MakepadOS Image"}
                    vm_run := QuietButton{width: Fill text: "Run MakepadOS Image"}
                }
            }
            vm_status := Body{draw_text.color: #a5b6ca text: "Choose a kernel to build a new image, or open an image to run it here."}
        }
        vm_live := View{
            visible: false width: Fill height: Fill flow: Down spacing: 8
            Row{
                vm_badge := Badge{text.text: "Starting virtual machine…"}
                Spacer{}
                vm_stop := DangerButton{text: "Stop"}
            }
            SolidView{
                width: Fill height: Fill align: Center draw_bg.color: #06090d
                vm_frame := Image{width: Fill height: Fill fit: ImageFit.Smallest}
            }
            vm_serial := Code{height: 32 text: "Waiting for serial output…"}
        }
    }

    mod.widgets.InstallerShell = View{
        width: Fill height: Fill flow: Down spacing: 16 padding: Inset{top: 22 right: 24 bottom: 16 left: 24}
        Row{
            height: 56 spacing: 14
            RoundedView{
                width: 44 height: 44 align: Center draw_bg.color: #ff5a36 draw_bg.border_radius: 11
                draw_bg.border_size: 1.0 draw_bg.border_color: #ff9879
                Ink{text: "↗" draw_text.color: #32140f draw_text.text_style.font_size: 20}
            }
            View{width: Fill height: Fit flow: Down spacing: 5
                Ink{text: "Install MakepadOS" draw_text.color: #f1f6fb draw_text.text_style.font_size: 22}
                host_line := Muted{width: Fill draw_text.wrap: Words text: "Looking at this Mac…"}
            }
            dry_pill := Badge{visible: false text.text: "Dry Run"}
        }
        target_bar := TargetSwitcher{}
        setup := SetupView{}
        installing := InstallingView{visible: false}
        done := DoneView{visible: false}
        console_view := ConsoleView{visible: false}
        uninstall_view := UninstallView{visible: false}
        startup_view := StartupView{visible: false}
        device_view := DevicePanel{visible: false}
        vm_view := VmImagePanel{visible: false}
        footer := Row{
            console_link := Link{text: "USB-C Console"}
            Muted{text: "·"}
            change := Link{text: "Advanced ▸"}
            Spacer{}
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
            "MakepadOS starts by itself".into(),
            "Hold Power at startup to choose macOS again.".into(),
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
        ("2", "Type this line, then your Mac user name and password".into(), String::new()),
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

    fn shows_pairing_notice(&self) -> bool {
        !self.simulated && self.mode() != StubMode::GuidedRecovery
            && (self.payloads.raw.is_some() || self.updating_stub())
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
            let target = if self.rigol.kind() == UsbKind::RaspberryPi5 { InstallerTarget::RaspberryPi5 } else { self.rigol.target };
            ui.label(cx, ids!(host_line)).set_text(cx, target.subtitle());
            ui.widget(cx, ids!(dry_pill)).set_visible(cx, self.rigol.dry_run && self.rigol.target != InstallerTarget::VmImage);
            return;
        }
        let line = match &self.host {
            None => "Looking at this Mac…".to_string(),
            Some(h) if !h.supported_apple_silicon => format!("{} · not a supported Apple Silicon Mac", h.cpu_brand),
            Some(h) => format!("{} · {} GiB free", h.cpu_brand, self.free_gib()),
        };
        ui.label(cx, ids!(host_line)).set_text(cx, &line);
        ui.widget(cx, ids!(dry_pill)).set_visible(cx, self.simulated);
    }

    /// The one line under "MakepadOS is installed": a macOS update since setup, else which
    /// OS starts by default.
    pub(crate) fn installed_note(&self) -> String {
        match &self.host {
            Some(h) if self.firmware_stale() => {
                format!("macOS updated to {} — update the boot firmware.", h.macos_version)
            }
            _ => match self.startup.disks.as_ref().and_then(StartupDisks::default_os) {
                Some(StartupOs::MakepadOs) => "MakepadOS starts when this Mac turns on.".into(),
                _ => "macOS still starts by default.".into(),
            },
        }
    }

    /// macOS was updated since the installed stub got its firmware: Update refreshes it.
    pub(crate) fn firmware_stale(&self) -> bool {
        match (&self.blessed_stub, &self.host) {
            (Some(stub), Some(h)) => self.updating_stub() && stub.firmware_stale(h),
            _ => false,
        }
    }

    /// Every technical fact the main card leaves out, for the Advanced drawer.
    pub(crate) fn payload_detail(&self) -> String {
        let row = |name: &str, p: Option<&VerifiedPayload>| match p {
            Some(p) => format!("{name}: {} · sha256 {}…", p.path.display(), short_hash(p)),
            None => format!("{name}: not found"),
        };
        let mut detail = vec![
            row("stage-1", self.payloads.raw.as_ref()),
            row("mach-o fallback", self.payloads.macho.as_ref()),
            row("kernel", self.payloads.kernel.as_ref()),
            row("OS Store", self.payloads.store.as_ref()),
        ];
        detail.extend(self.payloads.notes.iter().cloned());
        if !self.limits_error.is_empty() {
            detail.push(format!("resize limits: {}", self.limits_error));
        }
        detail.join("\n")
    }

    pub(crate) fn render_setup(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let installed = self.updating_stub();
        let resuming = !installed && self.is_dedicated() && self.existing_empty_stub();
        ui.widget(cx, ids!(installed_head)).set_visible(cx, installed);
        let ready = self.is_dedicated() && self.payloads.raw.is_some();
        ui.widget(cx, ids!(payload_row)).set_visible(cx, ready);
        if ready {
            let summary = match (self.payloads.store.is_some(), installed) {
                (true, true) => "Refresh Stage-1, replace the OS Store and copy Bluetooth and fleet keys.",
                (true, false) => "Stage-1, OS Store, Bluetooth and fleet keys",
                (false, _) => "Stage-1 only. Add store.img or store.img.lz4 to include apps and the OS Store.",
            };
            ui.label(cx, ids!(payload_summary)).set_text(cx, summary);
        }
        ui.widget(cx, ids!(space_row)).set_visible(cx, !(resuming || installed));
        ui.widget(cx, ids!(space_ready_row)).set_visible(cx, resuming);
        if installed {
            ui.label(cx, ids!(installed_note)).set_text(cx, &self.installed_note());
        } else if resuming {
            let badge = match self.existing_empty_stub_info() {
                Some(s) => format!("{} GiB ready", (s.stub_bytes + s.store_bytes + (1 << 29)) >> 30),
                None => "Ready".into(),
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
            ui.label(cx, ids!(size_value)).set_text(
                cx,
                &if self.data_store_gib > 0 { format!("{} GiB", self.data_store_gib) } else { "—".into() },
            );
        }
        if let Some(mut bar) = ui.widget(cx, ids!(apfs_bar)).borrow_mut::<ApfsBarView>() {
            bar.set_allocated(cx, self.allocated_bytes());
            bar.set_planned(cx, self.planned_bytes());
        }
        let files_missing = self.discovered && self.payloads.raw.is_none();
        ui.widget(cx, ids!(files_row)).set_visible(cx, files_missing);
        ui.button(cx, ids!(choose_folder)).set_enabled(cx, !self.is_busy());
        // The files row already says what is missing.
        let blocker = self.blocker();
        let status = match (&blocker, self.status.is_empty()) {
            (_, false) => self.status.clone(),
            (Some(_), true) if files_missing => String::new(),
            (why, true) => why.clone().unwrap_or_default(),
        };
        let pairings = self.shows_pairing_notice();
        ui.widget(cx, ids!(install_pairings)).set_visible(cx, pairings && !installed);
        ui.widget(cx, ids!(sync_pairings)).set_visible(cx, pairings && installed);
        ui.widget(cx, ids!(install_actions)).set_visible(cx, !installed);
        ui.widget(cx, ids!(installed_actions)).set_visible(cx, installed);
        if installed {
            ui.label(cx, ids!(installed_status)).set_text(cx, &status);
            ui.widget(cx, ids!(installed_status)).set_visible(cx, !status.is_empty());
            // A stale firmware makes Update the one mint action; else Reboot is.
            let stale = self.firmware_stale();
            for (id, shown) in [(ids!(update_primary), stale), (ids!(reboot_quiet), stale), (ids!(reboot_makepados), !stale), (ids!(update), !stale)] {
                ui.widget(cx, id).set_visible(cx, shown);
            }
            if let (true, Some(h)) = (stale, &self.host) {
                ui.button(cx, ids!(update_primary)).set_text(cx, &format!("Update for macOS {}", h.macos_version));
            }
            for id in [ids!(reboot_makepados), ids!(reboot_quiet)] {
                ui.button(cx, id).set_enabled(cx, !self.is_busy());
            }
            for id in [ids!(update), ids!(update_primary)] {
                ui.button(cx, id).set_enabled(cx, blocker.is_none());
            }
            ui.button(cx, ids!(sync_keys)).set_enabled(cx, !self.is_busy());
            ui.button(cx, ids!(uninstall_link)).set_enabled(cx, !self.is_busy());
        } else {
            ui.label(cx, ids!(status)).set_text(cx, &status);
            ui.button(cx, ids!(primary)).set_text(cx, if resuming { "Finish Setup" } else { "Install MakepadOS" });
            ui.button(cx, ids!(primary)).set_enabled(cx, blocker.is_none());
        }
        ui.widget(cx, ids!(advanced)).set_visible(cx, self.advanced);
        ui.button(cx, ids!(change)).set_text(cx, if self.advanced { "Advanced ▾" } else { "Advanced ▸" });
        if self.advanced {
            ui.text_input(cx, ids!(volume_name)).set_is_read_only(cx, resuming || installed);
            let name_error = check_volume_name(&self.volume_name).err().map(|e| e.to_string()).unwrap_or_default();
            ui.label(cx, ids!(name_error)).set_text(cx, &name_error);
            ui.drop_down(cx, ids!(stub_mode)).set_selected_item(cx, self.stub_choice);
            ui.button(cx, ids!(auto_find)).set_enabled(cx, !self.is_busy());
            ui.label(cx, ids!(pay_detail)).set_text(cx, &self.payload_detail());
        }
    }

    pub(crate) fn render_installing(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let phase = if self.phase.is_empty() { "Starting…" } else { &self.phase };
        ui.label(cx, ids!(phase)).set_text(cx, phase);
        ui.label(cx, ids!(percent)).set_text(cx, &format!("{}%", self.percent));
        ui.progress_bar(cx, ids!(progress)).set_value(cx, self.percent as f64 / 100.0);
        ui.label(cx, ids!(phase_detail)).set_text(cx, &self.phase_detail);
        ui.widget(cx, ids!(phase_detail)).set_visible(cx, self.install_busy && !self.phase_detail.is_empty());
        ui.widget(cx, ids!(progress_pairings)).set_visible(cx, self.install_busy && self.shows_pairing_notice());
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
            Some(a) if a.simulated => "Dry run finished: this is the last step".to_string(),
            _ if self.mode() == StubMode::GuidedRecovery => format!("{volume} is ready for macOS Recovery"),
            _ => "One last step: switch MakepadOS on".to_string(),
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
            vec!["No USB-C port yet".into()]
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
            (None, None, _) => "Waiting for the USB-C cable…".into(),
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
        // A second MakepadOS volume is told apart by its device.
        let labels: Vec<String> = if removals.is_empty() {
            vec!["MakepadOS".into()]
        } else {
            removals.iter().map(|r| format!("{}  ·  {}", r.name, r.device)).collect()
        };
        ui.drop_down(cx, ids!(rb_target)).set_labels(cx, labels);
        ui.drop_down(cx, ids!(rb_target)).set_selected_item(cx, self.rollback_index);
        ui.widget(cx, ids!(rb_target)).set_visible(cx, removals.len() > 1);
        let target = removals.get(self.rollback_index);
        let summary = match target {
            Some(r) => format!("Removes {} and gives its space back to macOS.", r.name),
            None if self.host.is_none() => "Looking at this Mac…".into(),
            None => "MakepadOS is not installed on this Mac.".into(),
        };
        ui.label(cx, ids!(rb_summary)).set_text(cx, &summary);
        // Removing a dedicated stub gives the startup disk back to macOS itself.
        let warning = match (target.and_then(|r| r.volume.as_ref()), self.host.as_ref().and_then(|h| h.default_boot_device.as_deref())) {
            (Some(t), Some(boot)) if boot.trim_start_matches("/dev/") == t.system_device => format!(
                "{} starts by default: choose Macintosh HD in System Settings › Startup Disk first.",
                t.volume_name
            ),
            _ => String::new(),
        };
        ui.label(cx, ids!(rb_boot_warning)).set_text(cx, &warning);
        ui.widget(cx, ids!(rb_boot_warning)).set_visible(cx, !warning.is_empty());
        let has_target = target.is_some();
        ui.widget(cx, ids!(rb_confirm_row)).set_visible(cx, has_target);
        ui.button(cx, ids!(rb_run)).set_enabled(cx, has_target && !self.is_busy());
        ui.label(cx, ids!(rb_status)).set_text(cx, &self.rollback_text);
        ui.widget(cx, ids!(rb_status)).set_visible(cx, !self.rollback_text.is_empty());
        // A boot stub has no one-line Terminal removal: its Store goes and
        // Macintosh HD grows back in the same reviewed step.
        let cmd = self.rollback_command();
        ui.widget(cx, ids!(rb_details)).set_visible(cx, cmd.is_some());
        ui.button(cx, ids!(rb_details)).set_text(cx, if self.rb_details { "Details ▾" } else { "Details ▸" });
        ui.widget(cx, ids!(rb_detail)).set_visible(cx, self.rb_details && cmd.is_some());
        ui.label(cx, ids!(rb_cmd)).set_text(cx, cmd.as_deref().unwrap_or_default());
        ui.button(cx, ids!(copy_diskutil)).set_text(cx, self.copy_label(CopyButton::Diskutil));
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
                    stub_container: Some(c.reference.clone()),
                    volume: None,
                })
            });
        let volumes = h.candidates.iter().map(|t| Removal {
            name: t.volume_name.clone(),
            device: t.system_device.clone(),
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
            (ids!(startup_view), Screen::Startup),
        ];
        // Another target's panel replaces this Mac's screens; their state stays.
        let apple = self.rigol.target == InstallerTarget::AppleSilicon;
        for (path, which) in screens {
            ui.widget(cx, path).set_visible(cx, apple && self.screen == which);
        }
        ui.widget(cx, ids!(footer)).set_visible(cx, apple && self.screen == Screen::Setup);
        self.rigol.render(cx, ui);
        if self.rigol.kind() == UsbKind::RaspberryPi5 { self.rigol.render_pi(cx, ui); }
        let vm = self.rigol.target == InstallerTarget::VmImage;
        ui.widget(cx, ids!(vm_view)).set_visible(cx, vm);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if vm { self.vm.render(cx, ui); }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        ui.widget(cx, ids!(target_vm)).set_visible(cx, false);
        if !apple {
            return;
        }
        match self.screen {
            Screen::Setup => self.render_setup(cx, ui),
            Screen::Installing => self.render_installing(cx, ui),
            Screen::Done => self.render_done(cx, ui),
            Screen::Console => self.render_console(cx, ui),
            Screen::Uninstall => self.render_uninstall(cx, ui),
            Screen::Startup => self.render_startup(cx, ui),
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
            assert!(second.1.contains("user name and password"));
            assert!(third.1.contains("starts by itself") && third.2.contains("Hold Power at startup to choose macOS"));
            assert!(!third.1.contains("Type reboot") && !third.2.contains("go.sh"), "no script names on the main steps");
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
    fn pairing_notice_precedes_live_installs_that_can_read_keychain() {
        let mut v = AppView::default();
        assert!(!v.shows_pairing_notice());
        v.payloads.raw = makepad_os_apple_installer::sim::payloads().raw;
        for (i, mode) in crate::app_view::STUB_CHOICES.into_iter().enumerate() {
            v.stub_choice = i;
            v.simulated = false;
            assert_eq!(v.shows_pairing_notice(), mode != StubMode::GuidedRecovery);
            v.simulated = true;
            assert!(!v.shows_pairing_notice());
        }
    }

    #[test]
    fn installed_note_names_a_macos_update_since_setup_in_one_line() {
        let mut v = AppView::default();
        assert_eq!(v.installed_note(), "macOS still starts by default.");
        let host = makepad_os_apple_installer::sim::host().unwrap();
        let build = host.macos_build.clone();
        let stub = |version: &str, build: &str, is_startup_disk: bool| makepad_os_apple_installer::ExistingBlessedStub {
            stub_name: "MakepadOS".into(), container_ref: "disk4".into(), stub_vg_uuid: String::new(), system_device: "disk4s1".into(),
            data_device: "disk4s2".into(), stub_bytes: 4 << 30, store_bytes: 60 << 30, macos_version: Some(version.into()),
            macos_build: build.into(), is_startup_disk,
        };
        v.volume_name = "MakepadOS".into();
        v.blessed_stub = Some(stub(&host.macos_version, &build, true));
        v.host = Some(host.clone());
        assert!(v.updating_stub() && !v.firmware_stale());
        assert!(v.shows_pairing_notice(), "Sync can request pairing keys even without installer files");
        assert_eq!(v.installed_note(), "macOS still starts by default.", "the same macOS as at setup says nothing");
        v.payloads.raw = makepad_os_apple_installer::sim::payloads().raw;
        v.blessed_stub = Some(stub(&host.macos_version, &build, false));
        assert_eq!(v.blocker(), None, "Update never waits for a password: the worker asks when bless needs one");
        const STALE: &str = "macOS updated to 26.1 — update the boot firmware.";
        for old in [stub("25.9", &build, true), stub(&host.macos_version, "25A1", true)] {
            v.blessed_stub = Some(old);
            assert!(v.firmware_stale());
            assert_eq!(v.installed_note(), STALE);
            assert_eq!(v.blocker(), None, "a firmware update is one click too");
        }
        v.volume_name = "Other".into();
        assert!(!v.firmware_stale(), "only the installed stub is updated");
        assert_eq!(v.installed_note(), "macOS still starts by default.");
        v.payloads.notes.push("a/raw/path: expected Raw stage-1 image".into());
        assert!(v.payload_detail().contains("expected Raw stage-1 image") && v.blocker().is_some_and(|why| !why.contains('/')), "paths stay in Advanced");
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
