//! The Splash layout of the target switcher and of the Rigol DHO800/DHO900
//! and x86-64 / NVIDIA panels inside `InstallerShell` (`panels.rs`). They
//! are written from `RigolView` (`rigol_view.rs`).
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
    let DangerButton = ButtonFlat{
        height: 34 padding: Inset{left: 16 right: 16}
        draw_bg +: {color: #5a3328 color_hover: #6e3e30 color_down: #4a2a21 color_focus: #5a3328 border_size: 0 border_radius: 8}
        draw_text +: {color: #ffd9c7 color_hover: #ffd9c7 color_down: #ffd9c7 color_focus: #ffd9c7}
    }
    let MintProgress = ProgressBar{height: 6 draw_bg +: {color_primary: #8fe2bf track_color: #243144}}
    let Field = TextInput{width: Fill height: 32}
    let Tab = RadioButtonTab{
        height: 32 padding: Inset{top: 6 right: 14 bottom: 6 left: 4}
        draw_bg +: {
            color: #151e2b color_active: #b8e8d6 border_radius: 8.0
            border_color: #243144 border_color_hover: #35465f border_color_down: #35465f
            border_color_active: #b8e8d6 border_color_focus: #35465f
        }
        draw_text +: {color: #a5b6ca color_active: #102820}
    }

    mod.widgets.TargetSwitcher = RoundedView{
        width: Fill height: Fit flow: Right spacing: 6 padding: 5 align: Align{y: 0.5}
        draw_bg.color: #101823 draw_bg.border_radius: 11
        draw_bg.border_size: 1.0 draw_bg.border_color: #243144
        target_apple := Tab{text: "Apple Silicon Mac" animator +: {active: {default: @on}}}
        target_rigol := Tab{text: "Rigol DHO800/900"}
        target_x86 := Tab{text: "x86-64 / NVIDIA"}
        Spacer{}
        Muted{text: "Choose what to install MakepadOS on"}
    }

    mod.widgets.RigolPanel = ScrollYView{
        width: Fill height: Fill flow: Down spacing: 12
        Card{
            Row{
                Key{text: "Signed package"}
                rigol_pkg_path := Field{empty_text: "Path to MakepadOS-<version>.mkp-dho900"}
            }
            Row{
                Key{text: "Release public key"}
                rigol_pubkey := Field{empty_text: "64 hex digits, or the release .pub file"}
                rigol_verify := MintButton{text: "Verify Package"}
            }
            rigol_pkg_card := Well{
                visible: false
                Row{
                    Badge{text.text: "Ed25519 signature valid · every SHA-256 matches"}
                    rigol_pkg_title := Ink{text: ""}
                }
                rigol_pkg_detail := Code{text: "" draw_text.color: #9fb3c8 draw_text.text_style: theme.font_code{font_size: 8.5}}
            }
            rigol_pkg_error := Body{visible: false text: "" draw_text.color: #f2bd8a draw_text.text_style.font_size: 9.5}
        }
        Row{
            spacing: 6
            rigol_mode_usb := Tab{text: "USB Stick" animator +: {active: {default: @on}}}
            rigol_mode_eth := Tab{text: "Ethernet Install"}
            rigol_mode_live := Tab{text: "Live Hot-Reload & AI"}
            Spacer{}
            rigol_dry := CheckBox{
                text: "Dry Run"
                draw_bg +: {border_size: 1.0 border_color: #6f8299 border_color_hover: #95a8bf border_color_focus: #95a8bf}
            }
        }
        rigol_scope_card := Card{
            visible: false
            Row{
                Key{text: "Scope IP"}
                rigol_ip := TextInput{width: 170 height: 32 empty_text: "192.0.2.10"}
                Muted{text: "ADB port"}
                rigol_port := TextInput{width: 80 height: 32 empty_text: "55555"}
                rigol_ping := SmallButton{text: "Ping"}
                rigol_ping_status := Muted{width: Fill text: ""}
            }
            Row{
                Key{text: "OTA key"}
                rigol_ota_key := Field{is_password: true empty_text: "This scope's 64 hex digit key: required to install, signs every push"}
            }
        }
        rigol_usb_panel := Card{
            Caps{text: "USB STICK"}
            Body{text: "The stick carries MakepadOS: the compressed Relax JIT host, the standard library and the source packs. A scope boots it from the front USB-A port once its MakepadOS recovery loader is in place (Ethernet Install, once). The scope's internal storage is not touched by this step." draw_text.color: #a5b6ca draw_text.text_style.font_size: 9.5}
            Row{
                Key{text: "USB image"}
                rigol_usb_out := Field{empty_text: "makepados-dho900-usb.img (written as a file)"}
            }
            Row{
                Muted{width: Fill draw_text.wrap: Words text: "Write the image to the whole stick with dd or an image writer afterwards: see docs/rigol/live-hotload.md."}
                rigol_usb_make := MintButton{text: "Build Bootable USB Stick"}
            }
        }
        rigol_eth_panel := Card{
            visible: false
            Caps{text: "ETHERNET INSTALL · BACKUP · RESTORE"}
            Body{text: "Plug your MakepadOS USB stick into the front USB-A port first (if using USB boot). With the scope running its stock Rigol firmware on your LAN (ADB over TCP, port 55555), Install backs up the stock partitions first (or keeps the stock backup already in the folder), flashes the recovery loader with this scope's OTA key, writes the A/B strike records, flips one 4-byte boot selector, and ends with sync + a clean Android reboot so /data unmounts without leaving a dirty ext4 journal. Never pull power while stock Android is running. Dual boot stays: after 3 failed boots, or 3 quick power cycles, the scope starts the stock firmware again." draw_text.color: #a5b6ca draw_text.text_style.font_size: 9.5}
            Muted{width: Fill draw_text.wrap: Words text: "ADB over TCP is plaintext and unauthenticated: install only on a LAN you trust. The backup folder is written once and never overwritten; Restore flashes the stock recovery from it."}
            Row{
                Key{text: "Stock backup folder"}
                rigol_backup_dir := Field{empty_text: "Required: an empty folder, or the one holding this scope's stock backup"}
            }
            Row{
                Key{text: "MakepadOS address"}
                rigol_net_ip := Field{empty_text: "Optional, IP/prefix like 192.0.2.20/24: where MakepadOS answers after the install"}
            }
            Row{
                rigol_backup := SmallButton{text: "Backup Stock"}
                rigol_install := MintButton{text: "Install Dual-Boot (max_strikes=3)"}
                Spacer{}
                rigol_restore := DangerButton{text: "Restore Stock Rigol"}
            }
        }
        rigol_live_panel := Card{
            visible: false
            Caps{text: "LIVE HOT-RELOAD & AI COMPANION"}
            Body{text: "makepad-dso runs on the scope under the Relax JIT, compiled on the device from the source in its store. A source file pushed to /overlay/src/<path> replaces that file; a warm reboot (about 4 s) recompiles the app with it. Push the shipped version of a file to undo it, or write the release's stick again to drop every overlay." draw_text.color: #a5b6ca draw_text.text_style.font_size: 9.5}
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
                Muted{width: Fill draw_text.wrap: Words text: "For Claude, Codex or Antigravity in your Makepad checkout: the loop, the commands and the safety rules."}
                rigol_push := MintButton{text: "Push Overlay & Warm Reboot"}
            }
        }
        Card{
            spacing: 8
            Row{rigol_progress := MintProgress{width: Fill value: 0.0}}
            rigol_status := Body{text: "Dry Run is on: the package and local files are read and checked for real; nothing is written to the scope or a stick." draw_text.color: #a5b6ca draw_text.text_style.font_size: 9.5}
            Well{
                height: 110
                rigol_log_scroll := ScrollYView{width: Fill height: Fill scroll_bars +: {auto_tail: true}
                    rigol_log := Code{text: "" draw_text.color: #9fb3c8 draw_text.text_style: theme.font_code{font_size: 8.5}}
                }
            }
        }
    }

    mod.widgets.X86Panel = View{
        width: Fill height: Fill flow: Down spacing: 12
        Card{
            Title{text: "x86-64 PC with an NVIDIA GPU"}
            Body{text: "MakepadOS boots a PC from UEFI: a GPT disk with one FAT32 EFI System Partition carries the loader, the LZ4 kernel, the Relax JIT image and a store. Signed .mkp-x86 releases are planned, on the Rigol package's model (Ed25519 over a strict manifest, SHA-256 per entry); this installer does not verify or write them yet." draw_text.color: #a5b6ca draw_text.text_style.font_size: 9.5}
            Well{
                Caps{text: "BUILD THE DISK IMAGE TODAY"}
                Code{text: "bash os/makepad_os/tools/build_baremetal_esp.sh makepados-x86.img"}
                Muted{width: Fill draw_text.wrap: Words text: "The script opens no device and overwrites nothing: write the image to a USB stick with your own disk tool and boot the PC from it."}
            }
            Row{
                x86_preview := SmallButton{text: "Workflow Preview"}
                Spacer{}
            }
            x86_preview_text := Code{visible: false text: "" draw_text.color: #9fb3c8}
        }
    }
}
