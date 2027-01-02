//! What a Stage-2 kernel starts once A/B slot selection has run: the stored resident, one
//! more try of a refused slot handoff, or the recovery console. Pure, so host tests cover it.
#![forbid(unsafe_code)]

/// The kernel the A/B selection asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotHandoff {
    /// This one, or no slot asked for another.
    Here,
    /// Another slot's kernel, whose handoff this kernel could not make.
    Refused,
}

/// What the stored resident asks of this kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resident {
    Missing,
    /// Its descriptor names this kernel's PAL version.
    Fits,
    /// No readable descriptor: the image's own entry check decides.
    Unchecked,
    /// It names another PAL version, so it would exit at entry.
    Needs(u32),
}

impl Resident {
    /// From the descriptor's PAL version, if the image has one.
    pub fn of(pal: Option<u32>, kernel_pal: u32) -> Self {
        match pal {
            Some(pal) if pal == kernel_pal => Self::Fits,
            Some(pal) => Self::Needs(pal),
            None => Self::Unchecked,
        }
    }

    /// The PAL version this resident needs, if a kernel image that provides `image_pal` could
    /// not run it. An image or resident that names no version is not refused here.
    pub fn refuses_kernel(self, image_pal: Option<u32>, running_pal: u32) -> Option<u32> {
        let needed = match self {
            Self::Fits => running_pal,
            Self::Needs(pal) => pal,
            Self::Missing | Self::Unchecked => return None,
        };
        image_pal.is_some_and(|pal| pal != needed).then_some(needed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootAction {
    /// Start the resident on this kernel.
    Launch,
    /// Record the retry, then restart: a cold boot may complete the handoff.
    Restart,
    /// Stay in the recovery console, reachable over USB-C and Ethernet.
    Recover(Recovery),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    NoResident,
    /// A pending trial this boot cannot confirm: another kernel's, or this one's with a resident
    /// it cannot run.
    Trial,
    /// The resident needs this PAL version.
    Pal(u32),
}

impl Recovery {
    /// Whether this boot stays in recovery. A trial does not: the machine restarts, each boot
    /// spends one of its tries, and the last one rolls it back. Without `progress` (a restart
    /// would find the same tries left, as when the store refuses the record) it would never end.
    pub fn holds(self, progress: bool) -> bool {
        self != Self::Trial || !progress
    }
}

/// When the restart due at `at` still comes. A host that turns up to repair the machine, over
/// USB-C or with a signed Ethernet request, calls it off for this boot.
pub fn trial_restart(at: Option<u64>, usb: bool, ethernet: bool) -> Option<u64> {
    at.filter(|_| !usb && !ethernet)
}

/// `trial`: another kernel's trial is unresolved. `pending_self`: this kernel is the one on
/// trial. `retried`: a restart has already retried this refused handoff.
pub fn boot_action(handoff: SlotHandoff, resident: Resident, trial: bool, pending_self: bool, retried: bool) -> BootAction {
    let recovery = match resident {
        _ if trial => Recovery::Trial,
        // It can never commit: the kernel it replaced may run this resident.
        Resident::Needs(_) if pending_self => return BootAction::Recover(Recovery::Trial),
        Resident::Missing => return BootAction::Recover(Recovery::NoResident),
        Resident::Needs(pal) => Recovery::Pal(pal),
        Resident::Fits | Resident::Unchecked => return BootAction::Launch,
    };
    // The selected kernel may confirm the trial or run the resident: one more cold start for its handoff.
    if handoff == SlotHandoff::Refused && !retried { BootAction::Restart } else { BootAction::Recover(recovery) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BootAction::*;
    use SlotHandoff::*;

    #[test]
    fn refused_handoff_restarts_once_then_holds_when_the_resident_needs_another_pal() {
        assert_eq!(boot_action(Refused, Resident::Needs(22), false, false, false), Restart);
        let held = boot_action(Refused, Resident::Needs(22), false, false, true);
        assert_eq!(held, Recover(Recovery::Pal(22)));
        assert!(matches!(held, Recover(r) if r.holds(true)));
        // The selected kernel is running: a restart cannot change what it provides.
        assert_eq!(boot_action(Here, Resident::Needs(23), false, false, false), Recover(Recovery::Pal(23)));
    }

    #[test]
    fn refused_handoff_launches_a_resident_this_kernel_runs() {
        for resident in [Resident::Fits, Resident::Unchecked] {
            for handoff in [Here, Refused] {
                assert_eq!(boot_action(handoff, resident, false, false, false), Launch);
            }
        }
    }

    #[test]
    fn unresolved_trial_retries_its_handoff_once_then_leaves_it_to_the_watchdog() {
        assert_eq!(boot_action(Refused, Resident::Fits, true, false, false), Restart);
        assert_eq!(boot_action(Refused, Resident::Fits, true, false, true), Recover(Recovery::Trial));
        assert_eq!(boot_action(Here, Resident::Missing, true, false, false), Recover(Recovery::Trial));
        assert!(!Recovery::Trial.holds(true));
    }

    #[test]
    fn a_trial_whose_attempt_was_not_recorded_holds_recovery() {
        let given_up = boot_action(Here, Resident::Fits, true, false, false);
        assert_eq!(given_up, Recover(Recovery::Trial));
        assert!(Recovery::Trial.holds(false), "a restart would spend no try, so no rollback would end it");
        assert!(!Recovery::Trial.holds(true));
        for recovery in [Recovery::NoResident, Recovery::Pal(22)] {
            assert!(recovery.holds(true) && recovery.holds(false));
        }
    }

    #[test]
    fn a_host_on_either_port_calls_the_trial_restart_off() {
        let at = Some(30);
        assert_eq!(trial_restart(at, false, false), at, "nobody is there");
        assert_eq!(trial_restart(at, true, false), None);
        let called_off = trial_restart(at, false, true);
        assert_eq!(called_off, None, "a signed request or an upload over Ethernet");
        assert_eq!(trial_restart(called_off, false, false), None, "and it stays off once the host is quiet");
    }

    #[test]
    fn a_kernel_on_trial_that_cannot_run_the_resident_gives_its_tries_up() {
        for retried in [false, true] {
            let given_up = boot_action(Here, Resident::Needs(25), false, true, retried);
            assert_eq!(given_up, Recover(Recovery::Trial));
            assert!(matches!(given_up, Recover(r) if !r.holds(true)));
        }
        // Rolled back or committed, the same mismatch stays reachable in recovery.
        assert_eq!(boot_action(Here, Resident::Needs(25), false, false, false), Recover(Recovery::Pal(25)));
        for resident in [Resident::Fits, Resident::Unchecked] {
            assert_eq!(boot_action(Here, resident, false, true, false), Launch, "a healthy trial starts");
        }
    }

    #[test]
    fn a_missing_resident_holds_without_a_restart() {
        assert_eq!(boot_action(Refused, Resident::Missing, false, false, false), Recover(Recovery::NoResident));
        assert!(Recovery::NoResident.holds(true));
    }

    #[test]
    fn resident_fits_only_its_own_pal_version() {
        assert_eq!(Resident::of(Some(22), 22), Resident::Fits);
        assert_eq!(Resident::of(Some(22), 14), Resident::Needs(22));
        assert_eq!(Resident::of(None, 22), Resident::Unchecked);
        // A kernel to stage must provide what the stored resident needs.
        assert_eq!(Resident::Fits.refuses_kernel(Some(26), 25), Some(25));
        assert_eq!(Resident::Needs(26).refuses_kernel(Some(26), 25), None, "the resident came first");
        assert_eq!(Resident::Fits.refuses_kernel(None, 25), None, "an older image names no version");
        assert_eq!(Resident::Missing.refuses_kernel(Some(26), 25), None);
    }
}
