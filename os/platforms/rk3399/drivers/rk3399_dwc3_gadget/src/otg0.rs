//! USB 2 device wiring of the RK3399's OTG0 port: `usb2phy0` to the DWC3 at
//! `0xfe80_0000`. The other controller, its PHY and the host0 half of this PHY
//! are never written.
//!
//! Register names, offsets and fields are from the vendor's RK3399 TRM, part 1
//! (GRF and CRU chapters). GRF and CRU registers are hiword-masked, so a write
//! changes only the bits it names. The sequence has host tests only; bring-up on
//! hardware has not confirmed it yet.
use makepad_os_core::drv::{Clock, Mmio};

pub const GRF_BASE: u64 = 0xff77_0000;
pub const CRU_BASE: u64 = 0xff76_0000;
/// `CRU_CLKGATE_CON6` bit 5 gates `clk_usb2phy0_ref`.
pub const CLKGATE_CON6: u32 = 0x318;
const PHY0_REF_GATE: u16 = 1 << 5;
/// `CRU_SOFTRST_CON18` bit 5 resets the OTG0 controller.
pub const SOFTRST_CON18: u32 = 0x448;
const OTG0_RESET: u16 = 1 << 5;
pub const USB3OTG0_CON1: u32 = 0x2434;
const U3_PORT_DISABLE: u16 = 1;
const U3_PORTS: u16 = 15 << 12;
pub const SOC_STATUS3: u32 = 0xe2ac;
const OTG_BVALID: u32 = 1 << 12;
pub const USB20_PHY0_CON0: u32 = 0xe450;
/// The charger-detection sources (12:7), both bypass selects (3:2) and the bit
/// that turns the OTG function of `usb3otg0` off (0).
const PHY0_NOT_OTG: u16 = 0x1f80 | 0x000d;
pub const USB20_PHY0_CON1: u32 = 0xe454;
const PHY0_UTMI_SEL: u16 = 1;
const PHY0_SUSPEND_N: u16 = 1 << 1;
const PHY0_IDDIG_SEL: u16 = 1 << 9;
const PHY0_IDDIG: u16 = 1 << 10;
const PHY0_SUSPEND_SEL: u16 = 1 << 11;
const PHY0_SUSPEND_SEL1: u16 = 1 << 12;
pub const USB3PHY0_CON0: u32 = 0xe580;
const USB3_TO_USB2: u16 = 1 << 3;
const VBUS_FROM_TCPC: u16 = 1 << 10;

fn field(io: &impl Mmio, reg: u32, mask: u16, value: u16) {
    io.w32(reg, u32::from(mask) << 16 | u32::from(value));
}
fn holds(io: &impl Mmio, reg: u32, mask: u16, value: u16) -> bool {
    io.r32(reg) & u32::from(mask) == u32::from(value)
}
/// Put PHY0 in device role and route the controller to USB 2 alone, then reset the
/// controller so it starts from that routing. The caller has powered the USB3 domain
/// and ungated the controller's clocks. True when every field reads back.
pub fn prepare(grf: &impl Mmio, cru: &impl Mmio, clock: &impl Clock) -> bool {
    const ROLE: u16 =
        PHY0_UTMI_SEL | PHY0_SUSPEND_N | PHY0_IDDIG_SEL | PHY0_IDDIG | PHY0_SUSPEND_SEL | PHY0_SUSPEND_SEL1;
    // The controller drives the UTMI bus, the ID pin reads "device", and the PHY stays awake.
    const DEVICE: u16 = PHY0_SUSPEND_N | PHY0_IDDIG_SEL | PHY0_IDDIG | PHY0_SUSPEND_SEL1;
    let fields = [
        (USB20_PHY0_CON0, PHY0_NOT_OTG, 0),
        (USB20_PHY0_CON1, ROLE, DEVICE),
        (USB3PHY0_CON0, USB3_TO_USB2 | VBUS_FROM_TCPC, USB3_TO_USB2),
        (USB3OTG0_CON1, U3_PORTS | U3_PORT_DISABLE, U3_PORT_DISABLE),
    ];
    field(cru, CLKGATE_CON6, PHY0_REF_GATE, 0);
    for (reg, mask, value) in fields {
        field(grf, reg, mask, value)
    }
    // The PHY's clock restarts after the role change.
    clock.wait(2_000_000);
    field(cru, SOFTRST_CON18, OTG0_RESET, OTG0_RESET);
    clock.wait(20_000);
    field(cru, SOFTRST_CON18, OTG0_RESET, 0);
    clock.wait(20_000);
    holds(cru, CLKGATE_CON6, PHY0_REF_GATE, 0)
        && holds(cru, SOFTRST_CON18, OTG0_RESET, 0)
        && fields.into_iter().all(|(reg, mask, value)| holds(grf, reg, mask, value))
}
/// Whether PHY0 sees a host's VBUS.
pub fn cable(grf: &impl Mmio) -> bool {
    grf.r32(SOC_STATUS3) & OTG_BVALID != 0
}
