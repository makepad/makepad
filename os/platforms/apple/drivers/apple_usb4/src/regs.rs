//! Configuration space fields the connection manager uses (USB4 chapter 8).

/// A bit field in one doubleword of a configuration space or capability.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// Doubleword index from the start of the space or capability.
    pub word: u16,
    shift: u32,
    width: u32,
}

impl Field {
    const fn new(word: u16, high: u32, low: u32) -> Field {
        Field { word, shift: low, width: high - low + 1 }
    }

    const fn bit(word: u16, bit: u32) -> Field {
        Field::new(word, bit, bit)
    }

    pub const fn mask(self) -> u32 {
        (u32::MAX >> (32 - self.width)) << self.shift
    }

    /// The field in a doubleword already read.
    pub const fn get(self, word: u32) -> u32 {
        (word & self.mask()) >> self.shift
    }

    /// `value` moved into place; bits that do not fit are dropped.
    pub const fn put(self, value: u32) -> u32 {
        value << self.shift & self.mask()
    }

    pub fn set(self, word: &mut u32, value: u32) {
        debug_assert!(value <= self.mask() >> self.shift);
        *word = *word & !self.mask() | self.put(value);
    }
}

/// Router configuration space (table 8-3).
pub mod router {
    use super::Field;
    pub const VENDOR: Field = Field::new(0, 15, 0);
    pub const PRODUCT: Field = Field::new(0, 31, 16);
    pub const UPSTREAM_ADAPTER: Field = Field::new(1, 13, 8);
    pub const MAX_ADAPTER: Field = Field::new(1, 19, 14);
    pub const DEPTH: Field = Field::new(1, 22, 20);
    pub const TOPOLOGY_HIGH: Field = Field::new(3, 23, 0);
    pub const TOPOLOGY_VALID: Field = Field::bit(3, 31);
    pub const NOTIFICATION_TIMEOUT: Field = Field::new(4, 7, 0);
    pub const MANAGER_VERSION: Field = Field::new(4, 15, 8);
    pub const VERSION_MAJOR: Field = Field::new(4, 31, 29);
    pub const NOT_TBT3: Field = Field::bit(5, 23);
    pub const PCIE_ON: Field = Field::bit(5, 24);
    pub const USB3_ON: Field = Field::bit(5, 25);
    pub const INTERNAL_HOST_ON: Field = Field::bit(5, 26);
    pub const HOST_GEN_T: Field = Field::bit(5, 28);
    pub const CONFIGURATION_VALID: Field = Field::bit(5, 31);
    pub const ROUTER_READY: Field = Field::bit(6, 24);
    pub const CONFIGURATION_READY: Field = Field::bit(6, 25);
    pub const UUID_HIGH: u16 = 7;
    pub const OPERATION_DATA: u16 = 9;
    pub const OPERATION_METADATA: u16 = 25;
    pub const OPERATION_OPCODE: Field = Field::new(26, 15, 0);
    pub const OPERATION_STATUS: Field = Field::new(26, 29, 24);
    pub const OPERATION_UNSUPPORTED: Field = Field::bit(26, 30);
    pub const OPERATION_VALID: Field = Field::bit(26, 31);
}

/// Router operations (table 8-26).
pub mod operation {
    pub const ALLOCATE_DP: u16 = 0x11;
    pub const DEALLOCATE_DP: u16 = 0x12;
    pub const BUFFER_ALLOCATION: u16 = 0x33;
}

/// Adapter configuration space (table 8-9).
pub mod adapter {
    use super::Field;
    pub const NEXT_CAPABILITY: Field = Field::new(1, 7, 0);
    /// Protocol, version and sub-type together (table 8-10).
    pub const TYPE: Field = Field::new(2, 23, 0);
    pub const NUMBER: Field = Field::new(3, 25, 20);
    pub const UNFLOWED_BUFFERS: Field = Field::new(4, 9, 0);
    pub const TOTAL_BUFFERS: Field = Field::new(4, 29, 20);
    pub const PLUGGED: Field = Field::bit(4, 30);
    pub const LOCK: Field = Field::bit(4, 31);
    pub const MAX_INPUT_HOP: Field = Field::new(5, 6, 0);
    pub const MAX_OUTPUT_HOP: Field = Field::new(5, 17, 11);
}

/// Capability headers and IDs (tables 8-7 and 8-8).
pub mod capability {
    use super::Field;
    pub const NEXT: Field = Field::new(0, 7, 0);
    pub const ID: Field = Field::new(0, 15, 8);
    pub const LANE: u8 = 1;
    pub const PROTOCOL: u8 = 4;
    pub const VENDOR: u8 = 5;
    pub const PORT: u8 = 6;
}

/// Lane adapter capability (table 8-12).
pub mod lane {
    use super::Field;
    pub const DISABLE: Field = Field::bit(1, 14);
    pub const SPEED: Field = Field::new(1, 19, 16);
    pub const WIDTH: Field = Field::new(1, 25, 20);
    pub const STATE: Field = Field::new(1, 29, 26);
}

/// USB4 port capability.
pub mod port {
    use super::Field;
    pub const DOWNSTREAM_RESET: Field = Field::bit(19, 0);
}

/// USB3 Gen X adapter capability (table 8-14).
pub mod usb3 {
    use super::Field;
    pub const VALID: Field = Field::bit(0, 30);
    pub const ENABLE: Field = Field::bit(0, 31);
    pub const MAX_RATE: Field = Field::new(4, 18, 12);
}

/// PCIe adapter capability (table 8-19).
pub mod pcie {
    use super::Field;
    pub const LTSSM: Field = Field::new(0, 28, 25);
    pub const ENABLE: Field = Field::bit(0, 31);
    pub const EXTENDED: Field = Field::bit(1, 0);
}

/// DisplayPort IN and OUT adapter capabilities (tables 8-16 and 8-17).
pub mod dp {
    use super::Field;
    pub const AUX_ENABLE: Field = Field::bit(0, 30);
    pub const VIDEO_ENABLE: Field = Field::bit(0, 31);
    pub const HPD: Field = Field::bit(2, 6);
    pub const LOCAL_CAP: u16 = 4;
    pub const REMOTE_CAP: u16 = 5;
    /// Fields of the local, remote and common capability words, shown at the local one.
    pub const VERSION: Field = Field::new(4, 3, 0);
    pub const RATE: Field = Field::new(4, 11, 8);
    pub const LANES: Field = Field::new(4, 14, 12);
    /// Every capability bit but the reserved and vendor-defined 21, 23, 28, 30 and 31.
    pub const CAP_FIELDS: u32 = 0x2f5f_ffff;
    pub const HANDSHAKE: Field = Field::bit(6, 25);
    pub const USB4_SOURCE: Field = Field::bit(6, 26);
}

/// Path configuration space entries (tables 8-21 to 8-23).
pub mod path {
    use super::Field;
    pub const OUTPUT_HOP: Field = Field::new(0, 6, 0);
    pub const OUTPUT_ADAPTER: Field = Field::new(0, 16, 11);
    pub const CREDITS: Field = Field::new(0, 23, 17);
    pub const PM_PACKETS: Field = Field::bit(0, 24);
    pub const VALID: Field = Field::bit(0, 31);
    pub const WEIGHT: Field = Field::new(1, 3, 0);
    pub const PRIORITY: Field = Field::new(1, 10, 8);
    pub const COUNTER_ENABLE: Field = Field::bit(1, 23);
    pub const INGRESS_FLOW: Field = Field::bit(1, 24);
    pub const EGRESS_FLOW: Field = Field::bit(1, 25);
    pub const INGRESS_SHARED: Field = Field::bit(1, 26);
    pub const EGRESS_SHARED: Field = Field::bit(1, 27);
    pub const PENDING: Field = Field::bit(1, 28);
}
