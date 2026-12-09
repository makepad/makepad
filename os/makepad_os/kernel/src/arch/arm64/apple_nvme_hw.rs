//! The internal SSD (`apple,nvme-ans2` in the FDT) and the MakepadOS store on it.
//!
//! Order: the PMGR domain on; a 2 MiB DMA arena allowed in the SART (one entry of our own,
//! iBoot's untouched); the ANS coprocessor woken through RTKit (its buffers come from the same
//! arena); `AnsNvme` started, which examines the GPT. Then `store_plan` decides, with reads
//! only: a verified store partition is mounted; an empty one is formatted only on a valid
//! `MKPFMT01` request; any other disk (macOS / APFS) is refused and never written.
//!
//! Shutdown (restart): store flushed, controller shut down and the coprocessor put to sleep,
//! then our SART entry removed. The arena is never reused while the coprocessor could reach it.
//!
//! Cost per tick: the coprocessor's mailbox drained (system endpoints: syslog, crashlog).
use super::apple_dma::ArenaDma;
use super::apple_hw::{pmgr_power_on, Regs, TimerClock};
use alloc::{boxed::Box, format, rc::Rc, string::String, vec};
use apple_ans_nvme::{store_plan, Access, AnsNvme, AppleSart, Coprocessor, SartGen, StorePlan};
use apple_rtkit::{rtkit, BufferProvider, Mailbox, MailboxKind, MboxMsg, Rtkit, RtkitEvent};
use core::cell::RefCell;
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{workspace_len, BlockDevice, Store};

const ARENA_BYTES: usize = 2 << 20;
/// The ASC block's mailbox, from the start of its register range (as the SMC's).
const ASC_MAILBOX: u32 = 0x8000;

struct ArenaBuffers(ArenaDma);
impl BufferProvider for ArenaBuffers {
    fn alloc_buffer(&mut self, _ep: u8, bytes: usize) -> Result<u64, HalError> {
        self.0.carve(bytes)
    }
}

type Kit = Rc<RefCell<Rtkit<Regs, ArenaBuffers, TimerClock>>>;

struct AnsCoprocessor {
    kit: Kit,
    mbox: Regs,
}
impl Coprocessor for AnsCoprocessor {
    fn boot(&mut self) -> Result<(), HalError> {
        // Firmware may have left it asleep: asking for ON makes it say HELLO again.
        let wake = MboxMsg::new(rtkit::EP_MGMT, rtkit::pwr_state(rtkit::MGMT_IOP_PWR_STATE, rtkit::PWR_ON));
        if !Mailbox::new(self.mbox, MailboxKind::AscV4).try_send(wake) {
            return Err(HalError::Io);
        }
        self.kit.borrow_mut().boot().map_err(|_| HalError::Io)
    }
    fn shutdown(&mut self) -> Result<(), HalError> {
        self.kit.borrow_mut().set_iop_power(rtkit::PWR_SLEEP).map_err(|_| HalError::Io)
    }
}

type Ans = AnsNvme<Regs, ArenaDma, TimerClock, AnsCoprocessor>;

enum Disk {
    Mounted(Store<'static, &'static mut Ans>),
    Bare(&'static mut Ans),
}

pub struct AnsStore {
    disk: Disk,
    kit: Kit,
    sart: AppleSart<Regs>,
    pub state: String,
}

impl AnsStore {
    pub fn probe(dtb: &DtbView) -> Result<Self, String> {
        let n = dtb.find_by_compatible("apple,nvme-ans2").filter(|n| n.is_enabled()).ok_or("no ANS2 node")?;
        if let Some(ps) = n.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64()) {
            pmgr_power_on(ps).map_err(|e| format!("power: {e}"))?;
        }
        let (nvme, nvme_len) = n.reg_by_name("nvme").ok_or("no NVMe registers")?;
        let (asc, _) = n.reg_by_name("asc").ok_or("no ASC registers")?;
        let (sart_base, _) = n.reg_by_name("sart").ok_or("no SART: DMA cannot be allowed")?;
        let gen = match n.prop("apple,sart-version").and_then(|p| p.as_u32()) {
            Some(2) => SartGen::V2,
            Some(3) => SartGen::V3,
            _ => return Err("unknown SART version".into()),
        };
        let nvme = Regs::map(nvme, u32::try_from(nvme_len.min(0x8_0000)).unwrap_or(0x8_0000))?;
        let asc = Regs::map(asc, ASC_MAILBOX + 0x4000)?;
        let mut sart = AppleSart::new(Regs::map(sart_base, 0x100)?, gen);
        let arena = ArenaDma::new(ARENA_BYTES).map_err(|_| "no memory for the DMA arena")?;
        let (pa, len) = arena.range();
        if let Err(e) = sart.add_region(pa, len) {
            arena.release();
            return Err(format!("SART: {e:?}"));
        }
        let mbox = asc.sub(ASC_MAILBOX, 0x4000);
        let kit = Rc::new(RefCell::new(Rtkit::new(mbox, MailboxKind::AscV4, Some(asc.sub(0, 0x4000)), ArenaBuffers(arena.clone()), TimerClock)));
        let coproc = AnsCoprocessor { kit: kit.clone(), mbox };
        // On failure the coprocessor may still hold buffers of the arena: it and our SART entry
        // stay, unused, until the machine restarts.
        let ans = AnsNvme::start(nvme, arena, TimerClock, coproc).map_err(|e| format!("ANS2 start: {e:?}"))?;
        let ans: &'static mut Ans = Box::leak(Box::new(ans));
        let raw: *mut Ans = ans;
        let plan = store_plan(ans).map_err(|e| format!("store probe: {e:?}"))?;
        let blocks = ans.block_count();
        let refusal = match ans.access() {
            Access::ReadOnly(r) => format!("{r:?}"),
            _ => String::new(),
        };
        let mut state = String::new();
        let disk = match plan {
            StorePlan::Mount | StorePlan::Format => {
                let ws: &'static mut [u8] = vec![0u8; workspace_len(blocks)].leak();
                let opened = if plan == StorePlan::Mount { Store::mount(ans, ws) } else { Store::format(ans, ws) };
                match opened {
                    Ok(s) => {
                        state = format!("{} store, {} MiB free", if plan == StorePlan::Mount { "mounted" } else { "formatted" }, s.free_blocks() * 4096 >> 20);
                        Disk::Mounted(s)
                    }
                    Err(e) => {
                        state = format!("store {plan:?} failed: {e:?}");
                        // SAFETY: the store that borrowed it was dropped with the error.
                        Disk::Bare(unsafe { &mut *raw })
                    }
                }
            }
            StorePlan::LeaveUnformatted => Disk::Bare(ans),
            StorePlan::Refused => Disk::Bare(ans),
        };
        if state.is_empty() {
            state = match plan {
                StorePlan::LeaveUnformatted => String::from("store partition empty, no format request: left alone"),
                _ => format!("not a MakepadOS disk ({refusal}): read-only, not mounted"),
            };
        }
        Ok(Self { disk, kit, sart, state })
    }

    /// Drains the coprocessor's mailbox: its system endpoints are answered there.
    pub fn poll(&mut self) -> Result<(), String> {
        let mut kit = self.kit.borrow_mut();
        for _ in 0..8 {
            match kit.poll() {
                Ok(None) => break,
                Ok(Some(RtkitEvent::App { ep })) => {
                    let _ = kit.recv(ep);
                }
                Ok(Some(_)) => {}
                Err(e) => return Err(format!("ANS RTKit: {e:?}")),
            }
        }
        Ok(())
    }

    /// Flushes the store, shuts the controller down and removes our SART entry.
    pub fn shutdown(self) -> Result<(), String> {
        let Self { disk, mut sart, .. } = self;
        let mut result = Ok(());
        let ans = match disk {
            Disk::Mounted(mut s) => {
                if let Err(e) = s.flush() {
                    result = Err(format!("store flush: {e:?}"));
                }
                s.into_device()
            }
            Disk::Bare(a) => a,
        };
        if let Err(e) = ans.shutdown() {
            result = result.and(Err(format!("ANS2 shutdown: {e:?}")));
        } else {
            sart.remove_os_region();
        }
        result
    }
}
