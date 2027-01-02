//! The Splash layout of the target switcher and of `DevicePanel`, the one
//! panel behind the USB Stick, x86-64 PC, Rigol DHO and Raspberry Pi 5 tabs inside
//! `InstallerShell` (`panels.rs`), written from `RigolView` (`rigol_view.rs`).
//!
//! Each tab is one card: pick, confirm, one button. Its rows are shown per
//! target; command previews, checks, paths and the log sit in the Details
//! card, closed by default.
//!
//! The palette and the small styles repeat `panels.rs`: canvas #0d131c,
//! card #151e2b with a #243144 border, mint #b8e8d6 / #8fe2bf on ink
//! #102820, amber #f2bd8a, wells #0a0f16 in the theme's code face.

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
        draw_text.text_style: theme.font_code{font_size: 9}
    }
    let Card = RoundedView{
        width: Fill height: Fit flow: Down spacing: 10 padding: 16
        draw_bg.color: #151e2b draw_bg.border_radius: 12
        draw_bg.border_size: 1.0 draw_bg.border_color: #243144
    }
    let Well = RoundedView{
        width: Fill height: Fit flow: Down spacing: 6 padding: Inset{top: 10 right: 14 bottom: 10 left: 14}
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
    let MintButton = ButtonFlat{
        height: 36 padding: Inset{left: 18 right: 18}
        draw_bg +: {color: #b8e8d6 color_hover: #d2f5e7 color_down: #97cdb9 color_focus: #b8e8d6 border_size: 0 border_radius: 8}
        draw_text +: {color: #102820 color_hover: #102820 color_down: #102820 color_focus: #102820}
    }
    let SmallButton = Button{height: 30}
    let QuietButton = Button{height: 36 padding: Inset{left: 16 right: 16}}
    let Link = ButtonFlatter{height: 30 padding: Inset{left: 6 right: 6} draw_text +: {color: #8493a8 color_hover: #dce5ef}}
    let AmberBadge = Badge{
        draw_bg.color: #2d2418
        text.draw_text.color: #f2bd8a
    }
    let Seg = RoundedView{
        width: Fit height: Fit flow: Right spacing: 6 padding: 5 align: Align{y: 0.5}
        draw_bg.color: #101823 draw_bg.border_radius: 11
        draw_bg.border_size: 1.0 draw_bg.border_color: #243144
    }
    let DangerButton = ButtonFlat{
        height: 36 padding: Inset{left: 18 right: 18}
        draw_bg +: {color: #5a3328 color_hover: #6e3e30 color_down: #4a2a21 color_focus: #5a3328 border_size: 0 border_radius: 8}
        draw_text +: {color: #ffd9c7 color_hover: #ffd9c7 color_down: #ffd9c7 color_focus: #ffd9c7}
    }
    let MintProgress = ProgressBar{height: 6 draw_bg +: {color_primary: #8fe2bf track_color: #243144}}
    let Field = TextInput{width: Fill height: 32}
    let Tick = CheckBox{draw_bg +: {border_size: 1.0 border_color: #6f8299 border_color_hover: #95a8bf border_color_focus: #95a8bf}}
    let Indent = View{width: Fill height: Fit flow: Down spacing: 8 padding: Inset{left: 160}}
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

    let TargetTab = Tab{padding: Inset{left: 10 right: 10}}
    mod.widgets.TargetSwitcher = RoundedView{
        width: Fill height: Fit flow: Right{wrap: true} spacing: 6 wrap_spacing: 6 padding: 5 align: Align{y: 0.5}
        draw_bg.color: #101823 draw_bg.border_radius: 11
        draw_bg.border_size: 1.0 draw_bg.border_color: #243144
        target_apple := TargetTab{text: "Apple Silicon Mac" animator +: {active: {default: @on}}}
        target_usb := TargetTab{text: "USB Stick"}
        target_x86 := TargetTab{text: "x86-64 PC"}
        target_rigol := TargetTab{text: "Rigol DHO"}
        target_vm := TargetTab{text: "VM / USB Image"}
        target_pi5 := TargetTab{text: "Raspberry Pi 5"}
    }

    let PiKey = Key{width: 86}
    mod.widgets.DevicePanel = ScrollYView{
        width: Fill height: Fill flow: Down spacing: 14
        Card{
            spacing: 16
            usb_kind_row := Row{
                PiKey{text: "Make for"}
                Seg{
                    width: Fill flow: Right{wrap: true} wrap_spacing: 6 align: Align{y: 0.5}
                    usb_kind_pc := Tab{text: "x86-64 PC" animator +: {active: {default: @on}}}
                    usb_kind_rigol := Tab{text: "Rigol DHO800/900"}
                    usb_kind_pi5 := Tab{text: "Raspberry Pi 5 SD"}
                }
            }
            usb_rigol_row := Row{
                PiKey{text: ""}
                Muted{width: Fill draw_text.wrap: Words text: "For a scope without a network; the Rigol DHO tab installs over Ethernet."}
            }
            pi_fields := View{
                visible: false width: Fill height: Fit flow: Down spacing: 8
                Row{
                    PiKey{text: "Action"}
                    pi_mode := DropDown{width: Fill height: 32 labels: ["Write Bootable SD Card" "Build SD Image (.img)" "Export SSH tryboot Kit"]}
                }
                Row{
                    PiKey{text: "Makepad"}
                    pi_repo := Field{empty_text: "Clean Git checkout"}
                    pi_pick_repo := SmallButton{text: "Choose…"}
                }
                Row{
                    PiKey{text: "Kernel"}
                    pi_kernel := Field{empty_text: "Build from source, or choose an ARM64 Image"}
                    pi_pick_kernel := SmallButton{text: "Choose…"}
                }
                pi_resident_row := Row{
                    PiKey{text: "Resident"}
                    pi_resident := Field{empty_text: "Build from source, or choose makepad-jit.elf"}
                    pi_pick_resident := SmallButton{text: "Choose…"}
                }
                pi_dtb_row := Row{
                    PiKey{text: "Stock DTB"}
                    pi_dtb := Field{empty_text: "bcm2712-rpi-5-b.dtb from the mounted card"}
                    pi_pick_dtb := SmallButton{text: "Choose…"}
                }
                pi_dtb_warning := Body{
                    draw_text.color: #f2bd8a draw_text.text_style.font_size: 9.5
                    text: "No DTB selected. Bare test mode may fail to boot. To keep the card’s stock DTB, choose it from the mounted boot partition before writing."
                }
                pi_tryboot_note := Muted{
                    width: Fill draw_text.wrap: Words
                    text: "Requires SSH and the Pi’s existing stock DTB. Raspberry Pi OS stays the default after the one-shot boot."
                }
                pi_prewarm := Tick{width: Fill flow: Right{wrap: true} align: Align{y: 0.5} active: true text: "Prewarm whole Makepad repo (ARM64 Relax O3 cache)"}
                Muted{width: Fill draw_text.wrap: Words text: "Use a trusted, clean checkout. Builds can run its code. Prewarming needs jit-prewarm on PATH or MAKEPAD_JIT_PREWARM."}
                pi_image_row := Row{
                    PiKey{text: "Image"}
                    pi_image := Field{empty_text: "New .img file"}
                    pi_pick_image := SmallButton{text: "Save as…"}
                }
                pi_kit_row := Row{
                    PiKey{text: "SSH kit"}
                    pi_kit := Field{empty_text: "New kit folder"}
                    pi_pick_kit := SmallButton{text: "Choose…"}
                }
            }
            usb_drive_row := Row{
                usb_drive_key := PiKey{text: "USB drive"}
                usb_drive := DropDown{width: Fill height: 32 labels: ["USB stick"]}
                usb_refresh := SmallButton{text: "Refresh"}
            }
            usb_empty := View{
                width: Fill height: Fit flow: Down spacing: 12 align: Align{x: 0.5 y: 0.5} padding: Inset{top: 18 bottom: 18}
                usb_empty_text := Muted{width: Fill draw_text.wrap: Words text: "Plug in a USB stick to get started." draw_text.text_style.font_size: 10.5}
                usb_rescan := SmallButton{text: "Refresh"}
            }
            pc_row := Row{
                Key{text: "This PC"}
                pc_uefi := Badge{text.text: "UEFI ready"}
                pc_host := Badge{text.text: "Windows detected"}
                pc_installed := Badge{text.text: "MakepadOS installed"}
                pc_warn := AmberBadge{text.text: ""}
                pc_note := Muted{width: Fill draw_text.wrap: Words text: ""}
                pc_recheck := Link{text: "Check Again"}
            }
            rigol_scope_row := Row{
                Key{text: "Scope"}
                rigol_ip := TextInput{width: 170 height: 32 empty_text: "IP address"}
                rigol_ping := SmallButton{text: "Connect"}
                rigol_ok := Badge{visible: false text.text: "Connected"}
                rigol_bad := AmberBadge{visible: false text.text: "Not reachable"}
            }
            x86_files := Row{
                Key{text: "Installer files needed" draw_text.color: #f2bd8a}
                x86_source := Field{empty_text: "Folder or .img file"}
                x86_choose := SmallButton{text: "Choose Folder…"}
                x86_check := SmallButton{text: "Check"}
            }
            x86_files_ok := Row{
                visible: false
                Key{text: "MakepadOS files"}
                Badge{text.text: "Ready"}
                x86_files_title := Muted{width: Fill text: ""}
                x86_change := Link{text: "Change…"}
            }
            rigol_files := View{
                width: Fill height: Fit flow: Down spacing: 16
                Row{
                    Key{text: "Installer file needed" draw_text.color: #f2bd8a}
                    rigol_pkg_path := Field{empty_text: "MakepadOS package"}
                    rigol_pkg_choose := SmallButton{text: "Choose…"}
                }
                Row{
                    Key{text: "Release key"}
                    rigol_pubkey := Field{empty_text: "Public key"}
                    rigol_verify := SmallButton{text: "Verify"}
                }
            }
            rigol_files_ok := Row{
                visible: false
                Key{text: "MakepadOS package"}
                Badge{text.text: "Verified"}
                rigol_pkg_title := Muted{width: Fill text: ""}
                rigol_change := Link{text: "Change…"}
            }
            files_error := Muted{visible: false width: Fill draw_text.wrap: Words draw_text.color: #f2bd8a text: ""}
            rigol_key_row := Row{
                Key{text: "Scope phrase"}
                rigol_ota_key := Field{is_password: true empty_text: "Six words (optional for installs)"}
            }
            rigol_backup_row := Row{
                Key{text: "Backup folder"}
                rigol_backup_dir := Field{empty_text: "Keeps the stock firmware safe"}
                rigol_backup_choose := SmallButton{text: "Choose…"}
            }
            rigol_boot_row := Row{
                Key{text: "Start up in"}
                Seg{
                    rigol_boot_makepados := Tab{text: "MakepadOS" animator +: {active: {default: @on}}}
                    rigol_boot_stock := Tab{text: "Stock Rigol"}
                }
                Spacer{}
                rigol_boot_run := QuietButton{text: "Switch Boot OS"}
            }
            rigol_wifi_row := View{
                width: Fill height: Fit flow: Down spacing: 6
                Row{
                    Key{text: "USB Wi-Fi"}
                    rigol_wifi_fw := Tick{width: Fill flow: Right{wrap: true} align: Align{y: 0.5} text: "Include USB Wi-Fi firmware (Realtek RTL8822BU / Archer T3U)"}
                }
                Row{
                    Key{text: ""}
                    Muted{width: Fill draw_text.wrap: Words text: "Downloads rtw8822b_fw.bin and the RTL8822B radio tables (2.4 and 5 GHz) from kernel.org at install time. The scope gets them in /firmware/rtw88/."}
                }
                rigol_wifi_now := Row{
                    Key{text: ""}
                    Muted{width: Fill draw_text.wrap: Words text: "Scope already runs MakepadOS? Add it now."}
                    rigol_wifi_install := QuietButton{text: "Install Wi-Fi Firmware"}
                }
            }
            usb_actions := Row{
                usb_confirm := Tick{width: Fill flow: Right{wrap: true} align: Align{y: 0.5} text: "Erase this stick"}
                usb_spacer := Spacer{}
                usb_create := MintButton{text: "Create USB Stick"}
            }
            x86_part_row := Row{
                x86_partitions := Tick{width: Fill flow: Right{wrap: true} align: Align{y: 0.5} text: "Give MakepadOS partitions of its own (Windows makes room from its own partition)"}
            }
            x86_size_row := Row{
                visible: false
                Key{text: "Sizes in GiB"}
                Muted{text: "Store"}
                x86_store_gb := TextInput{width: 80 height: 32 empty_text: "512"}
                Muted{text: "AI models"}
                x86_home_gb := TextInput{width: 80 height: 32 empty_text: "None"}
                x86_shared_home := Tick{text: "Show in Windows"}
            }
            x86_adopt_row := Row{
                visible: false
                x86_adopt := Tick{width: Fill flow: Right{wrap: true} align: Align{y: 0.5} text: "Install into the MakepadOS partitions already here and keep the files in them"}
            }
            pc_actions := Row{
                x86_boot_next := Tick{text: "Start MakepadOS on the next restart"}
                Spacer{}
                x86_dual_uninstall := DangerButton{text: "Uninstall"}
                x86_dual_install := MintButton{text: "Install MakepadOS"}
            }
            rigol_actions := Row{
                Muted{width: Fill draw_text.wrap: Words text: "Installs everything over Ethernet: no USB stick needed."}
                rigol_install := MintButton{text: "Install MakepadOS"}
            }
            dev_progress_row := View{
                visible: false width: Fill height: Fit
                dev_progress := MintProgress{width: Fill value: 0.0}
            }
            dev_status := Muted{visible: false width: Fill draw_text.wrap: Words text: ""}
        }
        pc_boot_card := Card{
            visible: false spacing: 16
            Row{
                Key{text: "Boot into"}
                Seg{
                    x86_boot_makepados := Tab{text: "MakepadOS" animator +: {active: {default: @on}}}
                    x86_boot_host := Tab{text: "Host OS"}
                }
                x86_next_only := Tick{text: "Next boot only"}
            }
            Row{
                x86_boot_status := Muted{width: Fill draw_text.wrap: Words text: ""}
                x86_set_default := QuietButton{text: "Set as Default"}
                x86_reboot := MintButton{text: "Reboot into MakepadOS"}
            }
        }
        Row{dev_details := Link{text: "Details ▸"} Spacer{}}
        dev_detail := Card{
            visible: false spacing: 14
            dev_dry := Tick{text: "Dry Run: nothing is written"}
            usb_detail := View{
                width: Fill height: Fit flow: Down spacing: 14
                Row{
                    usb_to_file := Tick{text: "Save an image file instead"}
                    usb_img_out := Field{empty_text: "New image file"}
                }
                usb_preview_well := Well{usb_preview := Code{text: "" draw_text.color: #b8e8d6 draw_text.text_style: theme.font_code{font_size: 8.5}}}
            }
            pc_detail := View{
                width: Fill height: Fit flow: Down spacing: 14
                x86_sim_row := Row{
                    Key{text: "Simulated PC"}
                    Seg{
                        x86_sim_windows := Tab{text: "Windows" animator +: {active: {default: @on}}}
                        x86_sim_linux := Tab{text: "Linux"}
                    }
                }
                Well{
                    Caps{text: "CHECKS"}
                    x86_dual_checks := Code{text: "" draw_text.text_style: theme.font_code{font_size: 8.5}}
                }
                Well{
                    Caps{text: "RUNS AFTER ONE ADMINISTRATOR PROMPT"}
                    x86_dual_preview := Code{text: "" draw_text.color: #b8e8d6 draw_text.text_style: theme.font_code{font_size: 8.5}}
                    x86_boot_preview := Code{text: "" draw_text.color: #b8e8d6 draw_text.text_style: theme.font_code{font_size: 8.5}}
                }
            }
            rigol_detail := View{
                width: Fill height: Fit flow: Down spacing: 14
                Row{
                    Key{text: "ADB port"}
                    rigol_port := TextInput{width: 90 height: 32 empty_text: "55555"}
                    Muted{text: "MakepadOS address"}
                    rigol_net_ip := Field{empty_text: "Optional, like 192.0.2.20/24"}
                }
                rigol_boot_from_makepados := Tick{text: "The scope runs MakepadOS now"}
                Well{rigol_boot_preview := Code{text: "" draw_text.color: #b8e8d6 draw_text.text_style: theme.font_code{font_size: 8.5}}}
                Row{
                    rigol_backup := SmallButton{text: "Back Up Stock Firmware"}
                    Spacer{}
                    rigol_restore := DangerButton{text: "Restore Stock Firmware" height: 30}
                }
                Caps{text: "LIVE RELOAD"}
                Row{
                    Key{text: "Changed file"}
                    rigol_overlay_file := Field{empty_text: "Local file to push"}
                }
                Row{
                    Key{text: "Path in the repo"}
                    rigol_overlay_path := Field{empty_text: "apps/commercial/dso/src/app.rs"}
                }
                Row{
                    rigol_copy_prompt := SmallButton{text: "Copy AI Agent Prompt"}
                    Spacer{}
                    rigol_push := SmallButton{text: "Push & Warm Reboot"}
                }
            }
            files_detail := Code{text: "" draw_text.color: #9fb3c8 draw_text.text_style: theme.font_code{font_size: 8.5}}
            Well{
                height: 130
                Caps{text: "LOG"}
                dev_log_scroll := ScrollYView{width: Fill height: Fill scroll_bars +: {auto_tail: true}
                    dev_log := Code{text: "" draw_text.color: #9fb3c8 draw_text.text_style: theme.font_code{font_size: 8.5}}
                }
            }
        }
    }
}
