//! The AGX GPU generations of M1..M5 and what each offers, by SoC.
//!
//! MakepadOS draws through the boot framebuffer until the AGX driver for a generation is
//! ready; this table is what that driver and the platform report key on.

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgxGen {
    /// M1 family.
    G13,
    /// M2 family.
    G14,
    /// M3 family.
    G15,
    /// M4 family.
    G16,
    /// M5 family.
    G17,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgxTier {
    /// Base chip ("G" variant).
    Base,
    /// Pro ("S").
    Pro,
    /// Max ("C").
    Max,
    /// Ultra ("D", two Max dies).
    Ultra,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgxDescriptor {
    /// The SoC's root `compatible` (e.g. "apple,t8103").
    pub soc: &'static str,
    pub gen: AgxGen,
    pub tier: AgxTier,
    /// The M-series family number (1 for M1 .. 5 for M5).
    pub family: u8,
    /// The largest GPU core count shipped with this SoC; None where it is not yet known.
    pub max_cores: Option<u16>,
    /// GPU dies (2 on Ultra).
    pub dies: u8,
    /// On-chip memory allocated per draw at run time (G15 on).
    pub dynamic_caching: bool,
    pub hw_ray_tracing: bool,
    pub mesh_shading: bool,
    /// Matrix units in every GPU core (G17).
    pub neural_accelerators: bool,
}

const fn d(soc: &'static str, gen: AgxGen, tier: AgxTier, max_cores: Option<u16>) -> AgxDescriptor {
    let modern = matches!(gen, AgxGen::G15 | AgxGen::G16 | AgxGen::G17);
    AgxDescriptor {
        soc,
        gen,
        tier,
        family: match gen {
            AgxGen::G13 => 1,
            AgxGen::G14 => 2,
            AgxGen::G15 => 3,
            AgxGen::G16 => 4,
            AgxGen::G17 => 5,
        },
        max_cores,
        dies: if matches!(tier, AgxTier::Ultra) { 2 } else { 1 },
        dynamic_caching: modern,
        hw_ray_tracing: modern,
        mesh_shading: modern,
        neural_accelerators: matches!(gen, AgxGen::G17),
    }
}

use AgxGen::*;
use AgxTier::*;

pub const AGX_TABLE: [AgxDescriptor; 19] = [
    d("apple,t8103", G13, Base, Some(8)),
    d("apple,t6000", G13, Pro, Some(16)),
    d("apple,t6001", G13, Max, Some(32)),
    d("apple,t6002", G13, Ultra, Some(64)),
    d("apple,t8112", G14, Base, Some(10)),
    d("apple,t6020", G14, Pro, Some(19)),
    d("apple,t6021", G14, Max, Some(38)),
    d("apple,t6022", G14, Ultra, Some(76)),
    d("apple,t8122", G15, Base, Some(10)),
    d("apple,t6030", G15, Pro, Some(18)),
    d("apple,t6031", G15, Max, Some(40)),
    d("apple,t6034", G15, Max, Some(30)),
    d("apple,t6032", G15, Ultra, Some(80)),
    d("apple,t8132", G16, Base, Some(10)),
    d("apple,t6040", G16, Pro, Some(20)),
    d("apple,t6041", G16, Max, Some(40)),
    d("apple,t8142", G17, Base, Some(10)),
    d("apple,t6050", G17, Pro, None),
    d("apple,t6051", G17, Max, None),
];

/// The descriptor of a SoC `compatible`; None for a SoC this table does not list.
pub fn by_soc(compatible: &str) -> Option<&'static AgxDescriptor> {
    AGX_TABLE.iter().find(|d| d.soc == compatible)
}

pub fn by_gen(gen: AgxGen) -> impl Iterator<Item = &'static AgxDescriptor> {
    AGX_TABLE.iter().filter(move |d| d.gen == gen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_table() {
        assert_eq!(by_soc("apple,t8103").map(|d| (d.gen, d.max_cores)), Some((G13, Some(8))));
        assert_eq!(by_soc("apple,t6022").map(|d| (d.gen, d.tier, d.dies)), Some((G14, Ultra, 2)), "M2 Ultra is two dies");
        assert_eq!(by_soc("apple,t8142").map(|d| (d.gen, d.family)), Some((G17, 5)));
        assert_eq!(by_soc("apple,t9999"), None);
        for gen in [G13, G14, G15, G16, G17] {
            assert!(by_gen(gen).any(|d| d.tier == Base), "{gen:?} has a base chip");
        }
        assert!(by_gen(G13).chain(by_gen(G14)).all(|d| !d.hw_ray_tracing && !d.mesh_shading && !d.dynamic_caching), "M1/M2 have none of the G15 features");
        assert!(by_gen(G15).chain(by_gen(G16)).chain(by_gen(G17)).all(|d| d.hw_ray_tracing && d.mesh_shading && d.dynamic_caching), "G15 onwards has all three");
        assert!(AGX_TABLE.iter().all(|d| d.neural_accelerators == (d.gen == G17)));
        let mut socs: alloc::vec::Vec<_> = AGX_TABLE.iter().map(|d| d.soc).collect();
        socs.sort();
        socs.dedup();
        assert_eq!(socs.len(), AGX_TABLE.len(), "every SoC once");
        assert!(AGX_TABLE.windows(2).all(|w| w[0].gen <= w[1].gen), "ordered by generation");
    }
}
