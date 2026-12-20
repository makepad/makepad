//! Which output's refresh paces the desktop: the Linux direct backend's `DisplayPacing`
//! and `pacing_choice`. Every other output shows the newest frame at its own refresh.

use super::OutputId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayPacing {
    /// One screen: its optimise-for output. Several: the fastest of theirs.
    #[default]
    Auto,
    Slowest,
    Fastest,
    /// This connector; while it is gone, `Auto`.
    Output(OutputId),
}

/// An output that shows a screen of the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacingCandidate {
    pub id: OutputId,
    pub refresh_mhz: u32,
    pub screen: u8,
    /// Its screen's optimise-for output.
    pub optimise: bool,
    pub primary: bool,
    /// On the compositor's GPU (no cross-GPU copy on the pacing path).
    pub rendering_gpu: bool,
}

/// The pacing output; ties prefer the primary, then the rendering GPU, then slice order.
pub fn pacing_choice(outputs: &[PacingCandidate], policy: &DisplayPacing) -> Option<OutputId> {
    let tie = |(i, c): &(usize, &PacingCandidate)| (!c.primary, !c.rendering_gpu, *i);
    let fastest = |only_optimise: bool| {
        outputs.iter().enumerate().filter(|(_, c)| !only_optimise || c.optimise).max_by_key(|x| (x.1.refresh_mhz, core::cmp::Reverse(tie(x)))).map(|(_, c)| c.id)
    };
    let auto = || {
        let first = outputs.first()?.screen;
        if outputs.iter().all(|c| c.screen == first) {
            outputs.iter().find(|c| c.optimise).map(|c| c.id)
        } else {
            fastest(true)
        }
    };
    match policy {
        DisplayPacing::Auto => auto(),
        DisplayPacing::Slowest => outputs.iter().enumerate().min_by_key(|x| (x.1.refresh_mhz, tie(x))).map(|(_, c)| c.id),
        DisplayPacing::Fastest => fastest(false),
        DisplayPacing::Output(want) => outputs.iter().find(|c| c.id.same_connector(want)).map(|c| c.id).or_else(auto),
    }
}
