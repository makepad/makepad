use crate::panes::wallpaper::{import_picture, list_pictures, preview_dark, style_index, SourceTab};
use crate::panes::*;
use crate::wire::{AiAction, AiState, AiStatus, GalleryItem};
use crate::{SettingsView, SETTINGS_MODULE};
use makepad_app_module::*;
use makepad_wm_api::os_settings::*;
use makepad_widgets::*;

#[test]
fn search_finds_pane_titles_and_setting_labels() {
    assert_eq!(search("").len(), Pane::ALL.len());
    let title = search("desktop & dock");
    assert_eq!((title.len(), title[0].pane, title[0].labels.len()), (1, Pane::DesktopDock, 0));
    let setting = search("  MAGNIF ");
    assert_eq!((setting.len(), setting[0].pane), (1, Pane::DesktopDock));
    assert_eq!((setting[0].labels.as_slice(), setting[0].cards.as_slice()), (&["Magnification"][..], &["card_dock"][..]));
    assert!(search("bluetooth").iter().any(|f| f.pane == Pane::MenuBar && f.cards == ["card_modules"]));
    assert!(search("bluetooth").iter().any(|f| f.pane == Pane::Network));
    assert!(search("zzz").is_empty());
    for pane in Pane::ALL {
        assert_eq!(Pane::from_name(pane.name()), Some(pane));
    }
}

#[test]
fn the_printers_page_lists_saved_printers_first_and_the_queue() {
    use crate::panes::printers::{badge, ink_pill, rows, Row};
    assert_eq!(search("9100")[0].pane, Pane::Printers);
    assert_eq!(search("printers & scanners")[0].pane, Pane::Printers);
    let printer = |id: &str, saved| PrinterRow { id: id.into(), saved, ..Default::default() };
    let status = PrintStatus {
        printers: vec![printer("found", false), printer("mine", true)],
        jobs: vec![PrintJobRow { id: 3, active: true, ..Default::default() }],
        loaded: true,
        ..Default::default()
    };
    let mut model = Model::default();
    assert!(model.apply_snapshot(&status.attach(&OsSettings::default().to_json())));
    assert_eq!(model.print, status);
    let list = rows(&model.print);
    assert_eq!(&list[..3], &[Row::Default, Row::Add, Row::Heading("Printers")]);
    assert_eq!(&list[3..], &[Row::Printer("mine".into()), Row::Printer("found".into()), Row::Heading("Print Queue"), Row::Job(3)]);
    model.print.jobs[0].active = false;
    assert_eq!(rows(&model.print).last(), Some(&Row::ClearFinished));
    assert_eq!(badge(&status.printers[0]).0, "Found");
    let ink = InkLevel { name: "Cyan".into(), color: 0x00ffff, percent: 8, low: true };
    assert_eq!(ink_pill(&ink), ("Cyan 8% \u{00b7} low".into(), 0x00ffff));
    assert_eq!(ink_pill(&InkLevel { percent: -1, ..ink }).0, "Cyan");
}

#[test]
fn the_window_is_narrow_below_640() {
    assert!(is_narrow(460.0) && is_narrow(639.9));
    assert!(!is_narrow(640.0) && !is_narrow(920.0));
}

#[test]
fn a_snapshot_binds_settings_and_ai_status() {
    let mut settings = OsSettings::default();
    settings.menu_bar.sound = MenuBarVisibility::Always;
    settings.wallpaper.source = WallpaperSource::Shader("flow".into());
    let ai = AiStatus {
        state: AiState::Offline,
        message: "no \"image\" model".into(),
        gallery: vec![GalleryItem { path: "/a.png".into(), favorite: true, ..Default::default() }],
        ..Default::default()
    };
    let snapshot = ai.attach(&settings.to_json());
    let mut model = Model::default();
    assert!(model.apply_snapshot(&snapshot));
    assert_eq!((&model.settings, &model.ai, model.connected), (&settings, &ai, true));
    assert_eq!(SourceTab::of(&model.settings.wallpaper.source), SourceTab::Shader);
    // a window manager that says nothing of AI leaves what was known
    assert!(model.apply_snapshot(&OsSettings::default().to_json()));
    assert_eq!(model.ai, ai);
    assert!(!model.apply_snapshot("not json"));
}

#[test]
fn actions_and_commands_do_not_read_as_each_other() {
    for action in [AiAction::Refresh, AiAction::Favorite { path: "/a b.png".into(), on: true }] {
        let json = action.to_json();
        assert_eq!(AiAction::from_json(&json), Some(action));
        assert_eq!(OsSettingsCommand::from_json(&json), None);
    }
    let command = OsSettingsCommand::SetOmarchyTheme("ai_wallpaper".into()).to_json();
    assert_eq!(AiAction::from_json(&command), None);
}

#[test]
fn the_preview_follows_style_and_mode() {
    assert_eq!(style_index("", ""), 0);
    assert_eq!(style_index("windows-dark", ""), 1);
    assert_eq!(style_index("", "windows-2000"), 2);
    assert_eq!(style_index("omarchy", "macos"), 3);
    let mut look = AppearanceSettings::default();
    assert!(!preview_dark(&look, true));
    look.theme_mode = ThemeMode::Dark;
    assert!(preview_dark(&look, false));
    look.theme_mode = ThemeMode::Auto;
    assert!(preview_dark(&look, true) && !preview_dark(&look, false));
}

#[test]
fn a_dropped_picture_is_copied_under_a_free_name() {
    let dir = std::env::temp_dir().join(format!("makepad-settings-import-{}", std::process::id()));
    let (from, into) = (dir.join("from"), dir.join("into"));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::write(from.join("sea.PNG"), b"picture").unwrap();
    std::fs::write(from.join("notes.txt"), b"no").unwrap();
    let first = import_picture(&from.join("sea.PNG"), &into).unwrap();
    let second = import_picture(&from.join("sea.PNG"), &into).unwrap();
    assert_eq!(first.file_name().unwrap(), "sea.PNG");
    assert_eq!(second.file_name().unwrap(), "sea 2.PNG");
    assert!(import_picture(&from.join("notes.txt"), &into).is_err());
    assert_eq!(std::fs::read_dir(&into).unwrap().count(), 2);
    // the page lists them, then what the desktop ships and the folder lacks
    let mut ai = AiStatus { pictures_dir: into.to_string_lossy().into_owned(), ..Default::default() };
    ai.shipped = vec!["/shipped/dusk.jpg".into()];
    let listed = list_pictures(&ai);
    assert_eq!((listed.len(), listed[2].as_str()), (3, "/shipped/dusk.jpg"));
    ai.pictures_dir = dir.join("none").to_string_lossy().into_owned();
    assert_eq!(list_pictures(&ai), ai.shipped);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_module_evaluates_light_and_dark_without_errors() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    cx.with_vm(makepad_widgets::script_mod);
    let vm_id = cx.alloc_splash_vm_with_grants(HostGrants::LOCAL_RESOURCES, None);
    for (at, dark) in [false, true].into_iter().enumerate() {
        let sheet = desktop_style::StyleSheet::load(desktop_style::DesktopStyle::Macos.sheet(dark));
        let storage = cx.storage("settings.test");
        let (replies, _upstream) = ReplySink::pair();
        let handles = InstanceHandles {
            scope: InstanceScope::new(1, at as u64 + 1),
            storage,
            viewport: Viewport { size: dvec2(920.0, 640.0) },
            replies,
        };
        let open = SETTINGS_MODULE.open_schema().empty_open().unwrap();
        let parts = cx.with_script_vm_id(vm_id, |vm| {
            // errors raised while widgets apply go to the log unless caught here
            vm.bx.captured_errors = Some(Vec::new());
            desktop_style::install(vm, sheet.clone());
            vm.with_reload(|vm| {
                makepad_widgets::widgets_mod(vm);
                desktop_style::apply_widgets(vm);
                SETTINGS_MODULE.register(vm);
            });
            let parts = SETTINGS_MODULE.create(vm, open, handles);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "dark={dark}: {errors:?}");
            parts
        });
        assert!(parts.root.borrow::<SettingsView>().is_some());
        assert_eq!(parts.executor.manifest().tools.len(), 2);
        cx.with_script_vm_id(vm_id, |vm| (parts.shutdown)(vm));
    }
    cx.free_splash_vm(vm_id);
}

fn hardware_model(status: HardwareStatus) -> Model {
    let mut model = Model::default();
    assert!(model.apply_snapshot(&status.attach(&OsSettings::default().to_json())));
    assert_eq!(model.hardware.as_ref(), Some(&status));
    model
}

#[test]
fn every_hardware_card_is_searchable_and_every_search_entry_has_a_card() {
    use crate::panes::hardware::{cards, is_hardware, PageState};
    let model = hardware_model(HardwareStatus::default());
    for pane in Pane::ALL.into_iter().filter(|p| is_hardware(*p)) {
        let drawn: Vec<&str> = cards(pane, &model, &PageState::default()).iter().map(|c| c.id).collect();
        assert!(!drawn.is_empty(), "{pane:?}");
        for &(of, card, label) in SEARCH_INDEX.iter().filter(|e| e.0 == pane) {
            assert!(drawn.contains(&card), "{of:?} {label}");
        }
        for card in drawn {
            assert!(SEARCH_INDEX.iter().any(|e| e.0 == pane && e.1 == card), "{pane:?} {card}");
        }
    }
    for (query, pane) in [("night light", Pane::Displays), ("alert", Pane::Sound), ("desk link remote", Pane::Network), ("vault", Pane::Storage), ("revoke", Pane::Privacy), ("shut down", Pane::General)] {
        assert!(search(query).iter().any(|f| f.pane == pane), "{query}");
    }
}

#[test]
fn a_page_offers_only_what_the_desktop_reports() {
    use crate::panes::hardware::{items, Control, Item, PageState, Press};
    let shown = PageState::default();
    let controls = |model: &Model, pane| -> Vec<Control> {
        items(pane, model, &shown, &[])
            .into_iter()
            .filter_map(|i| match i {
                Item::Row { row, .. } if row.control != Control::None => Some(row.control),
                _ => None,
            })
            .collect()
    };
    let empty = hardware_model(HardwareStatus::default());
    for pane in [Pane::Displays, Pane::Sound, Pane::Network, Pane::Storage, Pane::Privacy] {
        assert!(controls(&empty, pane).is_empty(), "{pane:?}");
    }
    assert!(matches!(items(Pane::Sound, &Model::default(), &shown, &[]).as_slice(), [Item::Note(_)]));
    let drive = VolumeRow { path: "/mnt/usb0".into(), used_bytes: Some(1), total_bytes: Some(4), can_eject: true, ..Default::default() };
    let model = hardware_model(HardwareStatus {
        volumes: Some(vec![drive]),
        vault: Some(VaultStatus::Unlocked),
        ..Default::default()
    });
    assert_eq!(
        controls(&model, Pane::Storage),
        vec![
            Control::Buttons(vec![("Safe Eject", Press::Send(HardwareAction::Eject("/mnt/usb0".into())))]),
            Control::Progress(0.25),
            Control::Buttons(vec![("Lock Now", Press::Send(HardwareAction::LockVault))]),
        ]
    );
    // a search narrows the page to its card
    let only = items(Pane::Storage, &model, &shown, &["card_vault"]);
    assert_eq!(only.len(), 2);
    assert!(matches!(&only[1], Item::Row { first: true, last: true, .. }));
}

#[test]
fn the_relax_cache_clears_only_where_the_desktop_can() {
    use crate::panes::hardware::{cards, Control, PageState, Press};
    let row = |clear: Option<CacheClear>, size: Option<&str>| {
        let jit = JitStatus { cache_size: size.map(str::to_string), clear, ..Default::default() };
        let model = hardware_model(HardwareStatus { jit: Some(jit), ..Default::default() });
        let card = cards(Pane::Storage, &model, &PageState::default()).into_iter().find(|c| c.id == "card_storage").unwrap();
        card.rows.into_iter().find(|r| r.title == "Relax cache").unwrap()
    };
    let button = Control::Buttons(vec![("Clear Cache", Press::Send(HardwareAction::ClearCache))]);
    let ready = row(Some(CacheClear::Ready), Some("142.3 MB"));
    assert_eq!((ready.note.as_str(), &ready.control), ("142.3 MB", &button));
    assert_eq!(row(None, Some("1.0 MB")).control, Control::None);
    assert_eq!(row(Some(CacheClear::Running), None).control, Control::None, "one clear at a time");
    let done = row(Some(CacheClear::Done), Some("0.0 MB"));
    assert!(done.note.starts_with("0.0 MB") && done.control == button);
    let left = row(Some(CacheClear::Reclaiming), Some("9.0 MB"));
    assert!(left.note.contains("open apps go later") && left.control == button);
    let failed = row(Some(CacheClear::Failed("no store".into())), Some("142.3 MB"));
    assert!(failed.note.ends_with("not cleared: no store") && failed.control == button);
}

/// The page as the desktop runs it: a real press on the button, and every action it makes
/// delivered as `Event::Actions`.
#[test]
fn one_click_on_clear_cache_asks_once() {
    use crate::panes::hardware::{items, Item, PageState};
    use makepad_widgets::makepad_platform::studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp};
    use std::{cell::RefCell, rc::Rc};
    let root = Rc::new(RefCell::new(WidgetRef::empty()));
    let asked = Rc::new(RefCell::new(Vec::new()));
    let (page, heard) = (root.clone(), asked.clone());
    let mut cx = Cx::new(Box::new(move |cx, event| {
        if let Event::Actions(actions) = event {
            heard.borrow_mut().extend(actions.iter().filter_map(|a| match a.downcast_ref::<makepad_wm_api::WmRequest>()? {
                makepad_wm_api::WmRequest::SettingsApply { patch_json } => HardwareAction::from_json(patch_json),
                _ => None,
            }));
        }
        let page = page.borrow().clone();
        page.handle_event(cx, event, &mut Scope::empty());
    }));
    cx.init_cx_os();
    let handles = InstanceHandles {
        scope: InstanceScope::new(1, 1),
        storage: cx.storage("settings.test"),
        viewport: Viewport { size: dvec2(920.0, 640.0) },
        replies: ReplySink::pair().0,
    };
    let parts = cx.with_vm(|vm| {
        makepad_widgets::script_mod(vm);
        SETTINGS_MODULE.register(vm);
        SETTINGS_MODULE.create(vm, SETTINGS_MODULE.open_schema().empty_open().unwrap(), handles)
    });
    *root.borrow_mut() = parts.root.clone();

    let status = HardwareStatus { jit: Some(JitStatus { clear: Some(CacheClear::Ready), ..Default::default() }), ..Default::default() };
    cx.action(makepad_wm_api::WmEvent::SettingsSnapshot { settings_json: status.attach(&OsSettings::default().to_json()) });
    cx.handle_actions();
    parts.root.borrow_mut::<SettingsView>().unwrap().open_pane(&mut cx, Pane::Storage);
    let mut target = ui_checks::UiCheckTarget::new(&mut cx);
    for _ in 0..2 { target.draw(&mut cx, &parts.root, dvec2(920.0, 640.0)); }
    let at = items(Pane::Storage, &hardware_model(status), &PageState::default(), &[]).iter()
        .position(|i| matches!(i, Item::Row { row, .. } if row.title == "Relax cache")).unwrap();
    let (_, row) = parts.root.portal_list(&cx, ids!(hardware_list)).get_item(at).unwrap();
    let button = row.button(&cx, ids!(b0)).area().rect(&cx);
    assert!(button.size.x > 0.0 && button.size.y > 0.0, "{button:?}");

    let (at, window, primary) = (button.center(), CxWindowPool::id_zero(), MouseButton::PRIMARY.bits());
    let clears = || asked.borrow().iter().filter(|a| **a == HardwareAction::ClearCache).count();
    for clicks in 1..=2 {
        let time = clicks as f64;
        cx.dispatch_studio_msg(StudioToApp::MouseDown(RemoteMouseDown { x: at.x, y: at.y, time, button_raw_bits: primary, ..Default::default() }), window, dvec2(0.0, 0.0));
        cx.dispatch_studio_msg(StudioToApp::MouseUp(RemoteMouseUp { x: at.x, y: at.y, time: time + 0.1, button_raw_bits: primary, ..Default::default() }), window, dvec2(0.0, 0.0));
        cx.handle_actions();
        assert_eq!(clears(), clicks, "one click, one request");
    }
    assert_eq!(asked.borrow().iter().filter(|a| **a == HardwareAction::Watch(true)).count(), 1, "the page is watched once");
}

/// The vault is unlocked and set up here, with a passphrase field the desktop reads from
/// this window; nothing sends the words.
#[test]
fn a_locked_vault_takes_its_passphrase_in_this_window() {
    use crate::panes::hardware::{cards, Control, PageState};
    let vault = |status| -> Control {
        let model = hardware_model(HardwareStatus { vault: Some(status), ..Default::default() });
        let card = cards(Pane::Storage, &model, &PageState::default()).into_iter().find(|c| c.id == "card_vault").unwrap();
        card.rows[0].control.clone()
    };
    assert_eq!(vault(VaultStatus::Locked), Control::Passphrase("Unlock"));
    assert_eq!(vault(VaultStatus::Uninitialized), Control::Passphrase("Set Up"));
    let mut state = PageState::default();
    assert_eq!(state.take_passphrase(), None);
    state.forget_passphrase();
    assert_eq!(state.take_passphrase(), None);
    assert!(!HardwareAction::UnlockVault.to_json().contains("passphrase"), "the action carries no words");
}

/// Each crash report reads in place: its summary, its text in full when shown, a copy of it,
/// and one Clear for all.
#[test]
fn crash_reports_show_in_full_and_copy_in_place() {
    use crate::panes::hardware::{cards, Control, PageState, Press};
    let first = "kernel fault at 0x40 (boot 7)\npc 0x1000\n#0 handle_irq".to_string();
    let second = "app domain crash: files (boot 8)".to_string();
    let model = hardware_model(HardwareStatus { crashes: Some(vec![first.clone(), second.clone()]), ..Default::default() });
    let rows = |crash| {
        let mut state = PageState::default();
        state.crash = crash;
        cards(Pane::General, &model, &state).into_iter().find(|c| c.id == "card_crashes").unwrap().rows
    };
    let closed = rows(None);
    assert_eq!(closed.len(), 3);
    assert_eq!(closed[0].control, Control::Buttons(vec![("Clear All", Press::Send(HardwareAction::ClearCrashes))]));
    assert_eq!((closed[1].title.as_str(), closed[1].note.as_str()), ("kernel fault at 0x40 (boot 7)", ""));
    assert_eq!(closed[1].control, Control::Buttons(vec![("View\u{2026}", Press::Show(Some(0))), ("Copy", Press::Copy(first.clone()))]));
    let open = rows(Some(0));
    assert_eq!(open[1].note, "pc 0x1000\n#0 handle_irq");
    assert_eq!(open[1].control, Control::Buttons(vec![("Hide", Press::Show(None)), ("Copy", Press::Copy(first))]));
    assert_eq!(open[2].title, second);
    let none = hardware_model(HardwareStatus { crashes: Some(Vec::new()), ..Default::default() });
    let cleared = cards(Pane::General, &none, &PageState::default()).into_iter().find(|c| c.id == "card_crashes").unwrap();
    assert_eq!(cleared.rows.len(), 1);
    assert_eq!(cleared.rows[0].control, Control::None);
}

#[test]
fn power_asks_first_and_a_tried_mode_can_be_kept() {
    use crate::panes::hardware::{cards, Control, PageState, Press};
    let model = hardware_model(HardwareStatus {
        power: PowerStatus { can_restart: true, ..Default::default() },
        display: Some(DisplayStatus { revert_seconds: Some(12), ..Default::default() }),
        ..Default::default()
    });
    let buttons = |confirm: Option<&HardwareAction>| -> Vec<(&'static str, Press)> {
        let mut state = PageState::default();
        state.confirm = confirm.cloned();
        cards(Pane::General, &model, &state)
            .into_iter()
            .filter(|c| c.id == "card_power")
            .flat_map(|c| c.rows)
            .filter_map(|r| match r.control {
                Control::Buttons(b) => Some(b),
                _ => None,
            })
            .flatten()
            .collect()
    };
    assert_eq!(buttons(None), vec![("Restart\u{2026}", Press::Ask(HardwareAction::Restart))]);
    assert_eq!(
        buttons(Some(&HardwareAction::Restart)),
        vec![("Restart Now", Press::Send(HardwareAction::Restart)), ("Cancel", Press::Back)]
    );
    assert_eq!(cards(Pane::Displays, &model, &PageState::default())[0].id, "card_confirm");
}

/// A radio the desktop cannot switch shows its network without a switch.
#[test]
fn wifi_has_a_switch_only_where_it_can_be_switched() {
    use crate::panes::hardware::{cards, Control, PageState, Switch};
    let rows = |net: NetworkStatus| {
        let model = hardware_model(HardwareStatus { network: Some(net), ..Default::default() });
        cards(Pane::Network, &model, &PageState::default()).remove(0).rows
    };
    let joined = NetworkStatus { online: Some(true), ssid: Some("Workshop".into()), signal_dbm: Some(-51), ..Default::default() };
    let fixed = rows(joined.clone());
    assert_eq!(fixed.len(), 2);
    assert!(!matches!(fixed[1].control, Control::Switch(..)));
    assert!(matches!(rows(NetworkStatus { wifi_on: Some(true), ..joined })[1].control, Control::Switch(Switch::Wifi, true)));
    assert_eq!(rows(NetworkStatus { online: Some(true), ..Default::default() }).len(), 1);
}

#[test]
fn switches_send_hardware_actions_or_the_saved_setting() {
    use crate::panes::hardware::{switched, Switch};
    let mut model = hardware_model(HardwareStatus { audio: Some(Default::default()), ..Default::default() });
    assert_eq!(switched(&mut model, Switch::OutputMute, true), Out::Hardware(HardwareAction::SetOutputMuted(true)));
    assert_eq!(model.hardware.as_ref().unwrap().audio.as_ref().unwrap().output_muted, Some(true));
    let Out::Command(OsSettingsCommand::Patch(patch)) = switched(&mut model, Switch::AutoUpdate, false) else { panic!("a setting") };
    assert_eq!(patch.updates, Some(UpdateSettings { check_automatically: false }));
    assert!(!model.settings.updates.check_automatically);
}

#[test]
fn shown_tile_matches_default_theme_picture_after_seeding() {
    use crate::panes::wallpaper::is_shown_tile;
    let mut model = Model::default();
    model.ai.pictures_dir = "/var/wallpapers".into();
    model.ai.theme_picture = "/src/apps/wm/resources/wallpapers/prism_glass.jpg".into();
    model.settings.wallpaper.source = WallpaperSource::Theme;
    assert!(is_shown_tile(&model, "/var/wallpapers/prism_glass.jpg", false));
    assert!(!is_shown_tile(&model, "/var/wallpapers/dawn_horizon.jpg", false));
    assert!(!is_shown_tile(&model, "/var/wallpapers/prism_glass.jpg", true));
}

/// Picking a zone asks the desktop for it and shows its time at once, before the answer.
#[test]
fn a_picked_time_zone_shows_its_time_and_is_asked_of_the_desktop() {
    use crate::panes::hardware::{cards, set, Control, PageState, Row};
    use crate::panes::time_zone::ZONES;
    use makepad_os_abi::time_zone::posix_rule;
    assert!(ZONES.iter().all(|zone| posix_rule(zone).is_some()));
    let mut state = PageState::default();
    state.now = 1_784_120_700; // 2026-07-15, 13:05 UTC
    let row = |model: &Model| -> Row {
        cards(Pane::General, model, &state).into_iter().find(|c| c.id == "card_time").unwrap().rows.remove(0)
    };
    let picked = |row: &Row| -> (usize, String) {
        let Control::Choice { labels, selected, actions } = &row.control else { panic!("a choice") };
        assert_eq!(labels.len(), actions.len());
        (labels.len(), labels[*selected].clone())
    };
    let mut model = hardware_model(HardwareStatus { time_zone: Some("UTC".into()), ..Default::default() });
    assert_eq!(picked(&row(&model)), (ZONES.len(), "UTC \u{00b7} 13:05".into()));
    assert_eq!(row(&model).note, "Wed 15 Jul 2026, 13:05 (UTC)");
    let Control::Choice { labels, actions, .. } = row(&model).control else { panic!("a choice") };
    let at = labels.iter().position(|l| l == "Amsterdam \u{00b7} 15:05").unwrap();
    let action = HardwareAction::SetTimeZone("Europe/Amsterdam".into());
    assert_eq!(actions[at], action);
    assert_eq!(set(&mut model, actions[at].clone()), Out::Hardware(action));
    assert_eq!(picked(&row(&model)), (ZONES.len(), "Amsterdam \u{00b7} 15:05".into()));
    assert_eq!(row(&model).note, "Wed 15 Jul 2026, 15:05 \u{00b7} Europe/Amsterdam (UTC+2)");
    // set elsewhere: a zone not listed, and a rule
    for (zone, label, offset) in [("Asia/Kabul", "Kabul \u{00b7} 17:35", "(UTC+4:30)"), ("EST5EDT,M3.2.0,M11.1.0", "EST5EDT \u{00b7} 09:05", "(UTC\u{2212}4)")] {
        let model = hardware_model(HardwareStatus { time_zone: Some(zone.into()), ..Default::default() });
        assert_eq!(picked(&row(&model)), (ZONES.len() + 1, label.into()));
        assert!(row(&model).note.ends_with(offset), "{}", row(&model).note);
    }
    // a desktop that does not set it offers nothing to pick
    assert_eq!(row(&hardware_model(HardwareStatus::default())).control, Control::None);
    assert_eq!(search("time zone")[0].cards, ["card_time"]);
}
