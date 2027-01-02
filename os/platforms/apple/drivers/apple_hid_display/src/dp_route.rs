//! Chooses the DisplayPort route of a Type-C port: DCP pipe -> display crossbar ->
//! `atcN-dpxbar` -> ATC PHY.
//!
//! The caller passes what the live device tree says as borrowed descriptors. Nodes are opaque
//! [`NodeId`]s, so a route names hardware without copying a base address, and no table here
//! repeats one. Selection is pure: it touches no register, and a chip without an evidence row
//! gets no route at all.
//!
//! Topology follows `docs/hw-specs/apple-m1-m6-hardware-paper.md` §8.1 and
//! `docs/hw-specs/apple-m4-t8132.md` §5.3.
#![forbid(unsafe_code)]

use crate::dptx::{PortAttributes, ROLE_DFP};

/// Crossbar port type of DisplayPort over USB-C (`[PROVISIONAL]` in the paper, §8.1).
pub const PORT_TYPE_USB_C_DP: u16 = 2;

/// SoCs whose crossbar and dpxbar topology is documented.
const KNOWN_SOCS: [&str; 1] = ["apple,t8132"];
/// `compatible` of the per-port crossbars on those SoCs.
const DPXBAR_COMPATIBLE: &str = "atc-dpxbar,t602x";

/// The caller's handle of a device-tree node (its phandle), from which it finds the `reg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeId(pub u32);

/// `display-crossbar0`: its endpoint names, in device-tree order.
#[derive(Clone, Copy, Debug)]
pub struct Crossbar<'a> {
    /// `ufp-endpoints`, e.g. `dispext0`.
    pub sources: &'a [&'a str],
    /// `dfp-endpoints`, e.g. `atc0`.
    pub outputs: &'a [&'a str],
}

/// An `atcN-dpxbar` node.
#[derive(Clone, Copy, Debug)]
pub struct Dpxbar<'a> {
    pub node: NodeId,
    pub name: &'a str,
    pub compatible: &'a str,
}

/// The ATC PHY behind a Type-C connector.
#[derive(Clone, Copy, Debug)]
pub struct TypeCPort<'a> {
    pub phy: NodeId,
    /// The crossbar output it hangs on, e.g. `atc0`.
    pub output: &'a str,
    /// Its `dp-switch-dfp-endpoint`.
    pub dfp_endpoint: u8,
}

/// An external display coprocessor.
#[derive(Clone, Copy, Debug)]
pub struct DcpInstance {
    pub node: NodeId,
    /// Its `dp-switch-ufp-endpoint`: the crossbar source it drives.
    pub ufp_endpoint: u8,
    /// It already drives another output, HDMI included.
    pub in_use: bool,
}

/// One complete path from a display pipe to a connector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpRoute {
    pub dcp: NodeId,
    pub dpxbar: NodeId,
    pub phy: NodeId,
    /// Crossbar source (`ufp`) and output (`dfp`) endpoints.
    pub source: u8,
    pub output: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteError {
    /// No evidence row for this SoC.
    UnknownChip,
    /// The output is not an ATC PHY: `dptx` and `lpdptx` have their own path.
    NotTypeC,
    /// The crossbar does not list the port's output.
    UnknownOutput,
    /// The PHY's endpoint number is not its output's place in the crossbar.
    EndpointMismatch,
    /// The port has no dpxbar.
    MissingDpxbar,
    /// The port's dpxbar is of an undocumented kind.
    UnknownDpxbar,
    /// Every display pipe on the crossbar is in use.
    NoFreeDcp,
}

impl DpRoute {
    /// Routes `port` from the first free DCP. `soc` is the root node's `compatible`.
    pub fn select(soc: &str, crossbar: &Crossbar, port: &TypeCPort, dpxbars: &[Dpxbar], dcps: &[DcpInstance]) -> Result<Self, RouteError> {
        if !KNOWN_SOCS.contains(&soc) {
            return Err(RouteError::UnknownChip);
        }
        if !is_numbered(port.output, "atc") {
            return Err(RouteError::NotTypeC);
        }
        let output = crossbar.outputs.iter().position(|&o| o == port.output).ok_or(RouteError::UnknownOutput)?;
        // The two numberings differ on the HDMI path, where endpoint 4 is the `dptx-phy` and
        // place 4 is `lpdptx`. A Type-C port is routed only where both agree.
        if output != usize::from(port.dfp_endpoint) {
            return Err(RouteError::EndpointMismatch);
        }
        let dpxbar = dpxbars.iter().find(|d| d.name.strip_suffix("-dpxbar") == Some(port.output)).ok_or(RouteError::MissingDpxbar)?;
        if dpxbar.compatible != DPXBAR_COMPATIBLE {
            return Err(RouteError::UnknownDpxbar);
        }
        let is_pipe = |d: &DcpInstance| crossbar.sources.get(usize::from(d.ufp_endpoint)).is_some_and(|s| is_numbered(s, "dispext"));
        let dcp = dcps.iter().find(|d| !d.in_use && is_pipe(d)).ok_or(RouteError::NoFreeDcp)?;
        Ok(Self { dcp: dcp.node, dpxbar: dpxbar.node, phy: port.phy, source: dcp.ufp_endpoint, output: port.dfp_endpoint })
    }

    /// The route word for the DCP's `ConnectTo`.
    pub const fn attributes(&self) -> PortAttributes {
        PortAttributes { role: ROLE_DFP, supports_hpd: 1, port_type: PORT_TYPE_USB_C_DP, port: 0, endpoint: self.output, domain: 0, address_valid: true }
    }
}

/// True for `prefix` followed by a number.
fn is_numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOC: &str = "apple,t8132";
    const XBAR: Crossbar = Crossbar {
        sources: &["dispext0", "dispext1", "dispext2", "dispext3", "scodec0"],
        outputs: &["atc0", "atc1", "atc2", "atc3", "lpdptx", "dptx"],
    };
    const DPXBARS: [Dpxbar; 3] = [bar(10, "atc0-dpxbar"), bar(11, "atc1-dpxbar"), bar(13, "atc3-dpxbar")];

    const fn bar(node: u32, name: &'static str) -> Dpxbar<'static> {
        Dpxbar { node: NodeId(node), name, compatible: DPXBAR_COMPATIBLE }
    }

    fn port(output: &str, dfp_endpoint: u8) -> TypeCPort<'_> {
        TypeCPort { phy: NodeId(20 + u32::from(dfp_endpoint)), output, dfp_endpoint }
    }

    fn dcps(in_use: [bool; 3]) -> [DcpInstance; 3] {
        [0u8, 1, 2].map(|i| DcpInstance { node: NodeId(30 + u32::from(i)), ufp_endpoint: i, in_use: in_use[usize::from(i)] })
    }

    fn select(p: &TypeCPort, dcps: &[DcpInstance]) -> Result<DpRoute, RouteError> {
        DpRoute::select(SOC, &XBAR, p, &DPXBARS, dcps)
    }

    #[test]
    fn each_port_gets_its_own_dpxbar_and_the_first_free_pipe() {
        for (name, output, dpxbar) in [("atc0", 0, 10), ("atc1", 1, 11), ("atc3", 3, 13)] {
            let r = select(&port(name, output), &dcps([true, false, false])).unwrap();
            assert_eq!(r, DpRoute { dcp: NodeId(31), dpxbar: NodeId(dpxbar), phy: NodeId(20 + u32::from(output)), source: 1, output });
        }
        assert_eq!(select(&port("atc0", 0), &dcps([true, true, false])).unwrap().source, 2);
        assert_eq!(select(&port("atc0", 0), &dcps([true; 3])), Err(RouteError::NoFreeDcp));
        let not_pipes = [4u8, 5].map(|ufp_endpoint| DcpInstance { node: NodeId(1), ufp_endpoint, in_use: false });
        assert_eq!(select(&port("atc0", 0), &not_pipes), Err(RouteError::NoFreeDcp), "scodec0, then no source at all");
    }

    #[test]
    fn undocumented_or_inconsistent_hardware_gets_no_route() {
        let free = dcps([false; 3]);
        for soc in ["apple,t8142", "apple,t6041", ""] {
            assert_eq!(DpRoute::select(soc, &XBAR, &port("atc0", 0), &DPXBARS, &free), Err(RouteError::UnknownChip));
        }
        for hdmi in ["dptx", "lpdptx", "atc", "atcx"] {
            assert_eq!(select(&port(hdmi, 4), &free), Err(RouteError::NotTypeC));
        }
        assert_eq!(select(&port("atc7", 7), &free), Err(RouteError::UnknownOutput));
        assert_eq!(select(&port("atc1", 0), &free), Err(RouteError::EndpointMismatch));
        assert_eq!(select(&port("atc2", 2), &free), Err(RouteError::MissingDpxbar));
        let odd = [Dpxbar { compatible: "atc-dpxbar,other", ..DPXBARS[0] }];
        assert_eq!(DpRoute::select(SOC, &XBAR, &port("atc0", 0), &odd, &free), Err(RouteError::UnknownDpxbar));
    }

    #[test]
    fn route_word_names_the_type_c_output() {
        let r = select(&port("atc3", 3), &dcps([true, false, false])).unwrap();
        assert_eq!(r.attributes().encode(), 0x0000_8030_0002_0101);
    }
}
