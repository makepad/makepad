//! RK3399 board peripherals and their device-tree bindings.
pub use dho900_fpga as fpga;
pub use dho900_input as input;
pub use makepad_os_mali as mali;
pub use makepad_os_rk3399_soc as soc;
pub use rk3399_display as display;
pub use rk3399_net_usb as network;
pub use rk3399_pcie_xdma as pcie;
pub use rk3399_vepu as vepu;

use makepad_os_core::dtb::{DtbNode, DtbView};
use network::dwc3_xhci::{USB3_HOST_BASE, USB3_OTG_BASE};

/// The controllers, by bit: 0 the host controller, 1 the OTG controller.
pub const USB_HOSTS: [(u64, &str); 2] = [(USB3_HOST_BASE, "fe900000"), (USB3_OTG_BASE, "fe800000")];

pub fn host_node<'a>(dtb: &DtbView<'a>, unit: &str) -> Option<DtbNode<'a>> {
    dtb.find_node(|n| n.unit_addr == unit && n.is_compatible("snps,dwc3"))
        .or_else(|| dtb.find_node(|n| n.unit_addr == unit && n.is_compatible("rockchip,rk3399-dwc3")))
}
