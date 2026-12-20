//! A song rendered offline: the mix, and stems by role (drums, bass,
//! vocals, the rest) tapped from that same render, so each stem is what its
//! loops put on the master bus with the whole score playing (a bass ducked
//! by the kick is heard ducked), at its level in the mix. A sung song also
//! renders its lead dry (no reverb or delay) for the pitch check.

use makepad_score_live::listen::{is_bass_line, ActiveLevel, BusTap};
use makepad_score_live::model::{InstKind, ScoreDoc};
use makepad_score_live::{render, source, LoadError, NoSamples, RenderOpts, Rendered};
use makepad_score_player::FxKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Drums,
    Bass,
    Vocals,
    Other,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::Drums, Role::Bass, Role::Vocals, Role::Other];

    pub fn name(self) -> &'static str {
        match self {
            Role::Drums => "drums",
            Role::Bass => "bass",
            Role::Vocals => "vocals",
            Role::Other => "other",
        }
    }
}

pub struct Stem {
    pub role: Role,
    pub loops: Vec<String>,
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

pub struct Song {
    pub doc: ScoreDoc,
    pub mix: Rendered,
    pub roles: Vec<(String, Role)>,
    pub stems: Vec<Stem>,
    /// Each unmuted loop's level on the bus where it sounds, dB against the
    /// whole bus (stingers, live inputs and loops the render never reached
    /// aside). Empty without stems.
    pub loop_levels: Vec<(String, f32)>,
    /// The sung lead alone and dry, with its loop's name.
    pub lead_vocal: Option<(String, Vec<f32>)>,
}

impl Song {
    pub fn stem(&self, role: Role) -> Option<&Stem> {
        self.stems.iter().find(|s| s.role == role)
    }
}

/// Every loop's role: by its instrument (a kit plays drums, a voice
/// sings), else by name and register ([`is_bass_line`] over the pitched
/// notes `notes_of` gives).
pub fn roles(doc: &makepad_score_live::model::AuthoredDoc, notes_of: &dyn Fn(&str) -> Vec<f32>) -> Vec<(String, Role)> {
    doc.loops
        .iter()
        .map(|l| {
            let kind = l.play.as_deref().and_then(|p| doc.inst(p)).map(|i| &i.kind);
            let drum_hits = l.hits.as_ref().is_some_and(|h| h.drum.is_some());
            let role = match kind {
                Some(InstKind::Drums { .. }) => Role::Drums,
                Some(InstKind::Native { native, .. }) if native == "drums" => Role::Drums,
                Some(InstKind::Voice { .. }) => Role::Vocals,
                _ if drum_hits => Role::Drums,
                _ if is_bass_line(&l.name, notes_of(&l.name).into_iter()) => Role::Bass,
                _ => Role::Other,
            };
            (l.name.clone(), role)
        })
        .collect()
}

/// `src` with every loop not in `keep` muted.
pub fn only(src: &str, doc: &makepad_score_live::model::AuthoredDoc, keep: &[String]) -> Result<String, String> {
    let mut out = src.to_string();
    for l in &doc.loops {
        if !keep.contains(&l.name) && !l.mute {
            out = makepad_edit_values::apply_splices(&out, 0, &[source::set_field(&out, &l.name, "mute", "true")?])?;
        }
    }
    Ok(out)
}

#[derive(Debug)]
pub enum RenderError {
    Load(LoadError),
    Edit(String),
}

impl From<LoadError> for RenderError {
    fn from(error: LoadError) -> Self { Self::Load(error) }
}

impl From<String> for RenderError {
    fn from(error: String) -> Self { Self::Edit(error) }
}

impl RenderError {
    pub fn into_message(self) -> String {
        match self {
            Self::Load(error) => render_error(error),
            Self::Edit(message) => message,
        }
    }
}

fn render_error(error: LoadError) -> String {
    error.describe(|diags| diags.iter().map(|diag| format!("{diag:?}")).collect::<Vec<_>>().join("; "))
}

pub fn render_mix(src: &str, opts: &RenderOpts, control: &makepad_score_live::PrepareControl) -> Result<Rendered, String> {
    render_mix_checked(src, opts, control).map_err(render_error)
}

pub fn render_mix_checked(src: &str, opts: &RenderOpts, control: &makepad_score_live::PrepareControl) -> Result<Rendered, LoadError> {
    render(src, opts, &NoSamples, control)
}

/// Render the mix, then each role's stem and a sung lead.
pub fn render_song(src: &str, opts: &RenderOpts, with_stems: bool, control: &makepad_score_live::PrepareControl) -> Result<Song, String> {
    render_song_checked(src, opts, with_stems, control).map_err(RenderError::into_message)
}

pub fn render_song_checked(src: &str, opts: &RenderOpts, with_stems: bool, control: &makepad_score_live::PrepareControl) -> Result<Song, RenderError> {
    let loaded = makepad_score_live::load_controlled(src, control)?;
    let doc = loaded.doc.clone();
    let whole_length = makepad_score_live::render::natural_length(&doc);
    // The roles are needed while rendering: each loop's first cycle says its register.
    let first = makepad_score_live::render::cycle_notes_of(makepad_score_live::model::read_document_controlled(src, control)?);
    let roles = roles(&doc, &|name| {
        first.iter().filter(|c| c.0 == name).flat_map(|c| c.3.iter().filter(|n| !n.3).map(|n| n.1)).collect()
    });
    let role_of: Vec<(String, usize)> = roles.iter().map(|(n, r)| (n.clone(), *r as usize)).collect();
    let each: Vec<(String, usize)> = doc.loops.iter().enumerate().map(|(i, l)| (l.name.clone(), i)).collect();
    let mut by_role = BusTap::new(&doc, &role_of, Role::ALL.len());
    let mut by_loop = BusTap::new(&doc, &each, each.len());
    let mut levels = vec![ActiveLevel::default(); each.len()];
    let mut whole = ActiveLevel::default();
    // Per role, then the whole bus: left and right before the limiter.
    let mut parts: Vec<[Vec<f32>; 2]> = vec![Default::default(); Role::ALL.len() + 1];
    let mix = makepad_score_live::render::render_loaded(loaded, opts, &NoSamples, control, &mut |frame, instance| {
        if !with_stems {
            return;
        }
        let pass = by_role.observe(frame, instance);
        let skip = (-pass.at).clamp(0, pass.frames as i64) as usize;
        let at = (pass.at + skip as i64).max(0) as usize;
        for (part, chunk) in parts.iter_mut().zip(pass.parts.iter().chain(std::iter::once(&pass.bus))) {
            for (out, chunk) in part.iter_mut().zip(chunk) {
                out.resize(at, 0.0);
                out.extend_from_slice(&chunk[skip..pass.frames]);
            }
        }
        let pass = by_loop.observe(frame, instance);
        for i in 0..pass.frames {
            whole.push(pass.bus[0][i], pass.bus[1][i]);
            for (level, part) in levels.iter_mut().zip(&pass.parts) {
                level.push(part[0][i], part[1][i]);
            }
        }
    })?;
    let mut stems = Vec::new();
    let mut loop_levels = Vec::new();
    if with_stems {
        for part in parts.iter_mut().flatten() {
            part.resize(mix.left.len(), 0.0);
        }
        // What the master (its gain and limiter) did to the bus, per sample.
        let bus = parts.pop().unwrap_or_default();
        let master: Vec<f32> = (0..mix.left.len()).map(|i| {
            let (l, r) = (bus[0][i], bus[1][i]);
            let energy = l * l + r * r;
            if energy > 1e-12 { ((mix.left[i] * l + mix.right[i] * r) / energy).clamp(0.0, 8.0) } else { 0.0 }
        }).collect();
        for (role, [mut left, mut right]) in Role::ALL.into_iter().zip(parts) {
            let loops: Vec<String> = roles.iter().filter(|(_, r)| *r == role).map(|(n, _)| n.clone()).collect();
            if loops.is_empty() || !mix.played.iter().any(|p| loops.contains(&p.loop_name)) {
                continue;
            }
            for (i, gain) in master.iter().enumerate() {
                left[i] *= gain;
                right[i] *= gain;
            }
            stems.push(Stem { role, loops, left, right });
        }
        // A loop without notes is only dead once the whole arrangement has
        // been heard; live inputs have nothing to play offline.
        let all_heard = mix.seconds() + 0.5 >= whole_length;
        let live = |l: &makepad_score_live::model::LoopDef| l.play.as_deref().and_then(|p| doc.inst(p)).is_some_and(|i| matches!(i.kind, InstKind::Input { .. } | InstKind::Midi { .. }));
        loop_levels = doc.loops.iter().zip(&levels)
            .filter(|(l, _)| !l.mute && l.stinger.is_none() && !live(l) && (all_heard || mix.played.iter().any(|p| p.loop_name == l.name)))
            .map(|(l, level)| (l.name.clone(), level.db() - whole.db())).collect();
    }
    let seconds = Some(mix.seconds());
    let opts = RenderOpts { seconds, ..opts.clone() };
    let lead = roles
        .iter()
        .filter(|(_, r)| *r == Role::Vocals)
        .map(|(n, _)| (n.clone(), mix.played.iter().filter(|p| &p.loop_name == n && !p.hit).count()))
        .filter(|(n, count)| *count > 0 && doc.loop_def(n).and_then(|l| l.play.as_deref()).and_then(|p| doc.inst(p)).is_some_and(|i| matches!(i.kind, InstKind::Voice { singers: 0 | 1, .. })))
        .max_by_key(|(_, count)| *count)
        .map(|(n, _)| n);
    let lead_vocal = match lead {
        Some(name) => {
            let mut dry = only(src, &doc, std::slice::from_ref(&name))?;
            for fx in doc.fx.iter().filter(|f| matches!(f.kind, FxKind::Reverb | FxKind::Delay)) {
                if let Ok(s) = source::set_field(&dry, &fx.name, "mix", "0") {
                    dry = makepad_edit_values::apply_splices(&dry, 0, &[s])?;
                }
            }
            let r = render_mix_checked(&dry, &opts, control)?;
            Some((name, r.left.iter().zip(&r.right).map(|(l, r)| 0.5 * (l + r)).collect()))
        }
        None => None,
    };
    Ok(Song { doc, mix, roles, stems, loop_levels, lead_vocal })
}

/// 16-bit stereo WAV bytes.
pub fn wav(rate: f32, left: &[f32], right: &[f32]) -> Vec<u8> {
    makepad_score_voice::render::wav_bytes(rate as u32, &[left, right])
}
