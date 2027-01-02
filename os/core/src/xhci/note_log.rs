//! A controller's notes in words, for the console.
use super::{Controller, DmaAlloc, Mmio, Note};
use core::fmt::Arguments;

/// Names a device that keeps leaving and coming back ever less often.
#[derive(Default)]
pub struct NoteLog {
    reconnect: Option<(Note, u64)>,
}

impl NoteLog {
    /// Hands `line` what controller `index` noted since the last call. Whether it stopped.
    pub fn write<M: Mmio, A: DmaAlloc>(&mut self, index: usize, ctl: &mut Controller<M, A>, line: &mut dyn FnMut(Arguments<'_>)) -> bool {
        let mut stopped = false;
        let mut next = ctl.take_note();
        while let Some(note) = next {
            next = ctl.take_note();
            // A reset can remove and re-address the same route in one pump.
            // Keep the first pair, every standalone removal and every error.
            if let Note::Gone { slot } = note {
                let pair = next.filter(|n| matches!(*n, Note::Addressed { slot: other, .. } if other == slot));
                if let Some((last, repeats)) = self.reconnect.as_mut() {
                    if pair == Some(*last) {
                        *repeats = repeats.saturating_add(1);
                        if repeats.is_power_of_two() {
                            line(format_args!("[xhci] {}: slot {} disconnect and re-address repeated {} times", index, slot, repeats));
                        }
                        next = ctl.take_note();
                        continue;
                    }
                }
                self.reconnect = pair.map(|address| (address, 0));
            }
            match note {
                Note::Addressed { slot, route, speed, vendor, product } => {
                    line(format_args!("[xhci] {}: slot {} on root port {} route {:#x}: {:?} speed, id {:04x}:{:04x}", index, slot, route.root_port, route.string, speed, vendor, product))
                }
                Note::Hub { slot, ports, usb3 } => line(format_args!("[xhci] hub ready: slot {}, {} ports, USB {}", slot, ports, if usb3 { 3 } else { 2 })),
                Note::Keyboard { slot, interface } => line(format_args!("[xhci] hid keyboard ready: slot {} interface {}", slot, interface)),
                Note::Mouse { slot, interface } => line(format_args!("[xhci] hid mouse ready: slot {} interface {}", slot, interface)),
                Note::Gone { slot } => line(format_args!("[xhci] {}: slot {} gone", index, slot)),
                Note::HubPortError { slot, port, fault } => line(format_args!("[xhci] {}: hub slot {} port {} status or clear failed: {:?}", index, slot, port, fault)),
                Note::Failed { route, step, fault } => {
                    line(format_args!("[xhci] {}: root port {} route {:#x}: no device brought up, {:?} failed: {:?}", index, route.root_port, route.string, step, fault))
                }
                Note::EndpointReset { slot, dci, code } => line(format_args!("[xhci] {}: slot {} endpoint {} reset after completion code {}", index, slot, dci, code)),
                Note::Stopped { status } => {
                    stopped = true;
                    line(format_args!("[xhci] controller {} stopped, status {:#x}", index, status));
                }
            }
        }
        let lost = ctl.take_notes_lost();
        if lost != 0 { line(format_args!("[xhci] {}: {} more notes than the driver keeps", index, lost)); }
        stopped
    }
}
