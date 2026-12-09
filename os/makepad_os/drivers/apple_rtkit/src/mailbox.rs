//! The 128-bit Apple coprocessor mailboxes for ASCv4, ASCv6 and M3.
//!
//! A message is two 64-bit words: word 0 is the payload, word 1 carries the endpoint in bits
//! 7:0. Writing `A2I_SEND1` posts the message, so word 0 is written first; reading
//! `I2A_RECV1` pops it, so word 0 is read first.

use crate::mmio::MmioBus;

/// Control register bits (A2I_CONTROL / I2A_CONTROL), both layouts.
pub const CONTROL_ENABLE: u32 = 1 << 0;
pub const CONTROL_FULL: u32 = 1 << 16;
pub const CONTROL_EMPTY: u32 = 1 << 17;

/// `CPU_CONTROL` in the coprocessor's ASC block, and its run bit.
pub const ASC_CPU_CONTROL: u32 = 0x44;
pub const ASC_CPU_CONTROL_RUN: u32 = 1 << 4;
pub const ASC_CPU_STATUS: u32 = 0x48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailboxKind {
    AscV4,
    AscV6,
    M3,
}

/// Register offsets of one mailbox layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailboxRegs {
    pub a2i_control: u32,
    pub a2i_send0: u32,
    pub a2i_send1: u32,
    pub i2a_control: u32,
    pub i2a_recv0: u32,
    pub i2a_recv1: u32,
}

impl MailboxKind {
    pub fn from_compatible(compatible: &str) -> Option<Self> {
        match compatible {
            "apple,asc-mailbox-v4" => Some(MailboxKind::AscV4),
            "iop,ascwrap-v6" | "apple,asc-mailbox-v6" => Some(MailboxKind::AscV6),
            "apple,m3-mailbox" | "apple,m3-mailbox-v2" => Some(MailboxKind::M3),
            _ => None,
        }
    }

    pub const fn regs(self) -> MailboxRegs {
        match self {
            MailboxKind::AscV4 | MailboxKind::AscV6 => MailboxRegs { a2i_control: 0x110, a2i_send0: 0x800, a2i_send1: 0x808, i2a_control: 0x114, i2a_recv0: 0x830, i2a_recv1: 0x838 },
            MailboxKind::M3 => MailboxRegs { a2i_control: 0x50, a2i_send0: 0x60, a2i_send1: 0x68, i2a_control: 0x80, i2a_recv0: 0xa0, i2a_recv1: 0xa8 },
        }
    }
}

/// One mailbox message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MboxMsg {
    pub ep: u8,
    pub data: u64,
}

impl MboxMsg {
    pub const fn new(ep: u8, data: u64) -> Self {
        Self { ep, data }
    }
    /// The two register words.
    pub const fn words(self) -> (u64, u64) {
        (self.data, self.ep as u64)
    }
    pub const fn from_words(w0: u64, w1: u64) -> Self {
        Self { ep: w1 as u8, data: w0 }
    }
}

pub struct Mailbox<M: MmioBus> {
    mmio: M,
    kind: MailboxKind,
    regs: MailboxRegs,
}

impl<M: MmioBus> Mailbox<M> {
    pub fn new(mmio: M, kind: MailboxKind) -> Self {
        Self { mmio, kind, regs: kind.regs() }
    }

    pub fn kind(&self) -> MailboxKind { self.kind }
    pub fn regs(&self) -> MailboxRegs { self.regs }

    pub fn mmio(&self) -> &M {
        &self.mmio
    }

    pub fn enable_outbox(&self) {
        let v = self.mmio.r32(self.regs.i2a_control);
        if v & CONTROL_ENABLE == 0 {
            self.mmio.w32(self.regs.i2a_control, v | CONTROL_ENABLE);
        }
    }

    /// The coprocessor's inbox has room.
    pub fn can_send(&self) -> bool {
        self.mmio.r32(self.regs.a2i_control) & CONTROL_FULL == 0
    }

    /// Posts `msg`; false (nothing written) when the inbox is full.
    pub fn try_send(&self, msg: MboxMsg) -> bool {
        if !self.can_send() {
            return false;
        }
        let (w0, w1) = msg.words();
        self.mmio.w64(self.regs.a2i_send0, w0);
        self.mmio.w64(self.regs.a2i_send1, w1);
        true
    }

    /// Pops the next message from the coprocessor, if any.
    pub fn recv(&self) -> Option<MboxMsg> {
        if self.mmio.r32(self.regs.i2a_control) & CONTROL_EMPTY != 0 {
            return None;
        }
        let w0 = self.mmio.r64(self.regs.i2a_recv0);
        let w1 = self.mmio.r64(self.regs.i2a_recv1);
        Some(MboxMsg::from_words(w0, w1))
    }
}
