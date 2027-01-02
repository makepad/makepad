//! BAR1 byte offsets and interrupt sources from docs/hw-specs/rpi5-rp1-io.md §§1, 3.

pub const BAR1_LEN: u32 = 0x40_0000;
pub const SYSINFO: u32 = 0;
pub const TBMAN: u32 = 0x00_4000;
pub const CLOCKS_MAIN: u32 = 0x01_8000;
pub const UART0: u32 = 0x03_0000;
pub const IO_BANK0: u32 = 0x0d_0000;
pub const SYS_RIO0: u32 = 0x0e_0000;
pub const PADS_BANK0: u32 = 0x0f_0000;
pub const ETH: u32 = 0x10_0000;
pub const ETH_CFG: u32 = 0x10_4000;
pub const PCIE_APBS: u32 = 0x10_8000;
pub const USBH0: u32 = 0x20_0000;
pub const USBH1: u32 = 0x30_0000;
pub const APB_STRIDE: u32 = 0x4000;

/// Translate an RP1 internal peripheral address to the mapped BAR1 window.
pub const fn bar1_offset(addr: u32) -> Option<u32> {
    let offset = addr.wrapping_sub(0x4000_0000);
    if offset < BAR1_LEN { Some(offset) } else { None }
}

pub const fn uart_offset(index: u8) -> Option<u32> {
    if index < 6 { Some(UART0 + index as u32 * APB_STRIDE) } else { None }
}

pub const APBS_SET: u32 = 0x800;
pub const APBS_CLR: u32 = 0xc00;

/// Atomic write aliases on RP1 APB peripherals.
#[derive(Clone, Copy, Debug)]
#[repr(u32)]
pub enum Alias {
    Xor = 0x1000,
    Set = 0x2000,
    Clear = 0x3000,
}

impl Alias {
    /// Accept only aligned, unaliased BAR1 offsets in blocks with known aliases.
    pub const fn offset(self, register: u32) -> Option<u32> {
        if register & 3 != 0 {
            return None;
        }
        let within = register % APB_STRIDE;
        let block = register - within;
        if block == PCIE_APBS && within < 0x400 {
            return match self {
                Self::Set => Some(register + APBS_SET),
                Self::Clear => Some(register + APBS_CLR),
                Self::Xor => None,
            };
        }
        let gpio = matches!(block & !0xffff, IO_BANK0 | SYS_RIO0 | PADS_BANK0)
            && block % 0x1_0000 < 3 * APB_STRIDE;
        if within < 0x1000 && (matches!(block, CLOCKS_MAIN | ETH_CFG) || gpio) {
            Some(register + self as u32)
        } else {
            None
        }
    }
}

// Keep the hardware order and the checked reverse lookup in one list.
macro_rules! irq_table {
    ($($irq:ident),+ $(,)?) => {
        /// RP1 interrupt source, numbered by MSI-X table index.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u8)]
        pub enum Irq { $($irq),+ }

        impl Irq {
            pub const ALL: [Self; 61] = [$(Self::$irq),+];
        }
    };
}

irq_table! {
    IoBank0, IoBank1, IoBank2, AudioIn, AudioOut, Pwm0, Eth,
    I2c0, I2c1, I2c2, I2c3, I2c4, I2c5, I2c6,
    I2s0, I2s1, I2s2, Sdio0, Sdio1,
    Spi0, Spi1, Spi2, Spi3, Spi4, Spi5,
    Uart0, Timer0, Timer1, Timer2, Timer3,
    UsbHost0, UsbHost0Int0, UsbHost0Int1, UsbHost0Int2, UsbHost0Int3,
    UsbHost1, UsbHost1Int0, UsbHost1Int1, UsbHost1Int2, UsbHost1Int3,
    Dma, Pwm1, Uart1, Uart2, Uart3, Uart4, Uart5,
    Mipi0, Mipi1, VideoOut, Pio0, Pio1, AdcFifo, PcieOut,
    Spi6, Spi7, Spi8, ProcMisc, Syscfg, Clocks, VbusCtrl,
}

impl Irq {
    pub const fn from_index(index: u8) -> Option<Self> {
        if (index as usize) < Self::ALL.len() { Some(Self::ALL[index as usize]) } else { None }
    }

    /// Level sources need IACK after service. USB edge triggering is [PROVISIONAL].
    pub const fn is_level(self) -> bool {
        (self as u8) < Self::UsbHost0 as u8 || self as u8 > Self::UsbHost1Int3 as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar1_and_alias_bounds() {
        assert_eq!(bar1_offset(0x3fff_ffff), None);
        assert_eq!(bar1_offset(0x4000_0000), Some(0));
        assert_eq!(bar1_offset(0x4010_0000), Some(ETH));
        assert_eq!(bar1_offset(0x403f_ffff), Some(0x3f_ffff));
        assert_eq!(bar1_offset(0x4040_0000), None);
        assert_eq!(uart_offset(5), Some(0x04_4000));
        assert_eq!(uart_offset(6), None);
        assert_eq!(Alias::Xor.offset(IO_BANK0 + 4), Some(0x0d_1004));
        assert_eq!(Alias::Set.offset(SYS_RIO0 + 4), Some(0x0e_2004));
        assert_eq!(Alias::Clear.offset(PADS_BANK0 + 0x8004), Some(0x0f_b004));
        assert_eq!(Alias::Set.offset(ETH_CFG + 0x20), Some(0x10_6020));
        assert_eq!(Alias::Set.offset(PCIE_APBS + 8), Some(0x10_8808));
        assert_eq!(Alias::Clear.offset(PCIE_APBS + 8), Some(0x10_8c08));
        assert_eq!(Alias::Xor.offset(PCIE_APBS + 8), None);
        for invalid in [ETH, USBH0, IO_BANK0 + 1, IO_BANK0 + 0x1000, IO_BANK0 + 0xc000,
                        PCIE_APBS + 0x400, 0x400d_0000] {
            assert_eq!(Alias::Set.offset(invalid), None);
        }
    }

    #[test]
    fn irq_indices_and_trigger_modes() {
        for index in 0..=60 {
            let irq = Irq::from_index(index).unwrap();
            assert_eq!(irq as u8, index);
            assert_eq!(irq.is_level(), !(30..40).contains(&index));
        }
        assert_eq!(Irq::from_index(0), Some(Irq::IoBank0));
        assert_eq!(Irq::from_index(6), Some(Irq::Eth));
        assert_eq!(Irq::from_index(25), Some(Irq::Uart0));
        assert_eq!(Irq::from_index(35), Some(Irq::UsbHost1));
        assert_eq!(Irq::from_index(60), Some(Irq::VbusCtrl));
        assert_eq!(Irq::from_index(61), None);
        assert_eq!(Irq::from_index(u8::MAX), None);
    }
}
