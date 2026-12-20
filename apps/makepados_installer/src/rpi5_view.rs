#![forbid(unsafe_code)]
//! The Pi tab and the Pi choice on the USB tab share one form. The device
//! panel owns the drive selection, erase confirmation and simulation lock.

use crate::rigol_view::{FolderPick, RigolView};
use crate::rigol_worker::RigolCmd;
use crate::rpi5_worker::Destination;
use makepad_widgets::makepad_platform::file_dialogs::{FileDialog, FileDialogAction};
use makepad_widgets::*;
use rpi5_img::Build;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PiMode {
    #[default]
    Card,
    Image,
    Tryboot,
}

impl PiMode {
    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::Card => "Write & Verify SD",
            Self::Image => "Build SD Image",
            Self::Tryboot => "Export SSH Kit",
        }
    }
}

impl RigolView {
    pub(crate) fn pi_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if self.is_busy() { return; }
        if let Some(i) = ui.drop_down(cx, ids!(pi_mode)).changed(actions) {
            self.pi_mode = match i {
                0 => PiMode::Card,
                1 => PiMode::Image,
                2 => PiMode::Tryboot,
                _ => return,
            };
            self.usb_confirmed = false;
            self.headline = Some(String::new());
            self.enter_target();
        }
        for id in [ids!(pi_repo), ids!(pi_kernel), ids!(pi_resident), ids!(pi_dtb), ids!(pi_image), ids!(pi_kit)] {
            if ui.text_input(cx, id).changed(actions).is_some() { self.headline = Some(String::new()); }
        }
        for action in actions {
            let Some(dialog) = action.downcast_ref::<FileDialogAction>() else { continue };
            let Some(path) = dialog.path() else { continue };
            for id in [live_id!(pi_kernel), live_id!(pi_resident), live_id!(pi_dtb), live_id!(pi_image)] {
                if dialog.id() == id {
                    ui.text_input(cx, &[id]).set_text(cx, &path.to_string_lossy());
                    self.headline = Some(String::new());
                }
            }
        }
        if ui.button(cx, ids!(pi_pick_repo)).clicked(actions) {
            self.folder_pick = Some(FolderPick::PiRepo);
            cx.open_select_folder_dialog(FileDialog::new().set_title("Choose a trusted Makepad checkout".into()));
        }
        if ui.button(cx, ids!(pi_pick_kernel)).clicked(actions) {
            cx.open_select_file_dialog(FileDialog::new().set_id(live_id!(pi_kernel)).set_title("Choose the Pi 5 ARM64 Image".into()));
        }
        if ui.button(cx, ids!(pi_pick_resident)).clicked(actions) {
            cx.open_select_file_dialog(FileDialog::new().set_id(live_id!(pi_resident)).set_title("Choose the ARM64 MakepadOS resident ELF".into()));
        }
        if ui.button(cx, ids!(pi_pick_dtb)).clicked(actions) {
            cx.open_select_file_dialog(FileDialog::new().set_id(live_id!(pi_dtb))
                .set_title("Choose the stock Pi 5 device tree".into())
                .add_filter("Device tree".into(), vec!["dtb".into()]));
        }
        if ui.button(cx, ids!(pi_pick_image)).clicked(actions) {
            cx.open_save_file_dialog(FileDialog::new().set_id(live_id!(pi_image)).set_filename("makepados-pi5.img".into()));
        }
        if ui.button(cx, ids!(pi_pick_kit)).clicked(actions) {
            self.folder_pick = Some(FolderPick::PiKit);
            cx.open_select_folder_dialog(FileDialog::new().set_title("Where should the makepados-tryboot folder go?".into()));
        }
    }

    fn pi_destination(&self, image: Option<PathBuf>, kit: Option<PathBuf>) -> Result<Destination, String> {
        match self.pi_mode {
            PiMode::Card => Ok(Destination::Card(self.confirmed_drive()?)),
            PiMode::Image => Ok(Destination::Image(image.ok_or("Choose a new SD image file.")?)),
            PiMode::Tryboot => Ok(Destination::Tryboot(kit.ok_or("Choose a new SSH kit folder.")?)),
        }
    }

    pub(crate) fn request_pi(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        if self.is_busy() { return; }
        let path = |id: &[LiveId]| {
            let s = ui.text_input(cx, id).text();
            (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()))
        };
        let Some(repo) = path(ids!(pi_repo)) else {
            self.headline = Some("Choose a trusted Makepad checkout.".into());
            return;
        };
        let dest = match self.pi_destination(path(ids!(pi_image)), path(ids!(pi_kit))) {
            Ok(dest) => dest,
            Err(e) => { self.headline = Some(e); return; }
        };
        let mut build = Build::new(repo);
        build.kernel = path(ids!(pi_kernel));
        if self.pi_mode != PiMode::Tryboot {
            build.dtb = path(ids!(pi_dtb));
            build.jit_elf = path(ids!(pi_resident));
        }
        build.prewarm = ui.check_box(cx, ids!(pi_prewarm)).active(cx);
        let cmd = RigolCmd::RaspberryPi5 { build, dest, dry_run: self.dry_run };
        self.usb_confirmed = false;
        self.headline = None;
        self.start_job(cmd, "Preparing Raspberry Pi 5 files…".into());
    }

    pub(crate) fn render_pi(&self, cx: &mut Cx, ui: &WidgetRef) {
        let busy = self.is_busy();
        let kit = self.pi_mode == PiMode::Tryboot;
        let dtb_missing = ui.text_input(cx, ids!(pi_dtb)).text().trim().is_empty();
        ui.drop_down(cx, ids!(pi_mode)).set_selected_item(cx, self.pi_mode as usize);
        ui.widget(cx, ids!(pi_resident_row)).set_visible(cx, !kit);
        ui.widget(cx, ids!(pi_dtb_row)).set_visible(cx, !kit);
        ui.widget(cx, ids!(pi_dtb_warning)).set_visible(cx, !kit && dtb_missing);
        ui.widget(cx, ids!(pi_tryboot_note)).set_visible(cx, kit);
        ui.widget(cx, ids!(pi_image_row)).set_visible(cx, self.pi_mode == PiMode::Image);
        ui.widget(cx, ids!(pi_kit_row)).set_visible(cx, kit);
        for id in [ids!(pi_repo), ids!(pi_kernel), ids!(pi_resident), ids!(pi_dtb), ids!(pi_image), ids!(pi_kit)] {
            ui.text_input(cx, id).set_is_read_only(cx, busy);
        }
        for id in [ids!(pi_pick_repo), ids!(pi_pick_kernel), ids!(pi_pick_resident), ids!(pi_pick_dtb), ids!(pi_pick_image), ids!(pi_pick_kit)] {
            ui.button(cx, id).set_enabled(cx, !busy);
        }
        ui.widget(cx, ids!(pi_mode)).set_disabled(cx, busy);
        ui.widget(cx, ids!(pi_prewarm)).set_disabled(cx, busy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::{InstallerTarget, UsbKind};
    use crate::usb_stick::{self, DriveAddr};

    #[test]
    fn pi_form_loads_with_prewarm_and_switches_between_card_image_and_kit() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let ui = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            vm.capture_errors();
            crate::script_mod(vm);
            let value = script_eval!(vm, { use mod.widgets.* InstallerShell{} });
            let ui = WidgetRef::script_from_value(vm, value);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
            ui
        });
        let mut app = crate::app_view::AppView::default();
        app.rigol.set_dry_run(true);
        app.rigol.usb = Some(usb_stick::scan(true).unwrap());
        let target = ui.widget(&cx, ids!(target_pi5)).widget_uid();
        let actions = cx.capture_actions(|cx| cx.widget_action(target, RadioButtonAction::Clicked));
        app.handle_actions(&mut cx, &ui, &actions);
        assert_eq!(app.rigol.target, InstallerTarget::RaspberryPi5);
        assert!(ui.widget(&cx, ids!(pi_fields)).visible());
        assert!(ui.widget(&cx, ids!(pi_dtb_warning)).visible());
        assert!(ui.check_box(&cx, ids!(pi_prewarm)).active(&cx));
        assert!(ui.widget(&cx, ids!(usb_confirm)).visible());
        assert!(!ui.widget(&cx, ids!(x86_files)).visible());
        let mode = ui.widget(&cx, ids!(pi_mode)).widget_uid();
        let actions = cx.capture_actions(|cx| cx.widget_action(mode, DropDownAction::Select(1)));
        app.handle_actions(&mut cx, &ui, &actions);
        assert!(ui.widget(&cx, ids!(pi_image_row)).visible());
        assert!(!ui.widget(&cx, ids!(usb_confirm)).visible());
        let actions = cx.capture_actions(|cx| cx.widget_action(mode, DropDownAction::Select(2)));
        app.handle_actions(&mut cx, &ui, &actions);
        assert!(ui.widget(&cx, ids!(pi_kit_row)).visible());
        assert!(!ui.widget(&cx, ids!(pi_dtb_row)).visible());
        assert!(!ui.widget(&cx, ids!(pi_resident_row)).visible());
        assert!(!ui.widget(&cx, ids!(pi_image_row)).visible());
    }

    #[test]
    fn pi_card_requires_a_fresh_confirmation_and_exports_ignore_the_drive() {
        let mut view = RigolView::default();
        view.select_target(InstallerTarget::RaspberryPi5);
        assert_eq!(view.kind(), UsbKind::RaspberryPi5);
        assert_eq!(view.pi_mode, PiMode::Card);
        assert!(view.pi_destination(None, None).is_err());
        view.set_dry_run(true);
        view.usb = Some(usb_stick::scan(true).unwrap());
        assert!(!view.can_create_usb());
        view.usb_confirmed = true;
        assert!(view.can_create_usb());
        let Destination::Card(drive) = view.pi_destination(None, None).unwrap() else { panic!() };
        assert_eq!(drive.addr, DriveAddr::Sim);
        view.select_target(InstallerTarget::UsbStick);
        view.usb_kind = UsbKind::RaspberryPi5;
        assert_eq!(view.kind(), UsbKind::RaspberryPi5);
        assert!(!view.usb_confirmed);
        view.pi_mode = PiMode::Image;
        assert!(view.pi_destination(None, Some("kit".into())).is_err());
        assert!(matches!(view.pi_destination(Some("disk.img".into()), None), Ok(Destination::Image(_))));
        view.pi_mode = PiMode::Tryboot;
        assert!(view.pi_destination(Some("disk.img".into()), None).is_err());
        assert!(matches!(view.pi_destination(None, Some("kit".into())), Ok(Destination::Tryboot(_))));
    }
}
