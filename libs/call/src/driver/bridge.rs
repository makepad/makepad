//! Network-thread mixer for guests whose only path into the voice mesh is this host.
use super::{voice::VOICE_PAYLOAD, GuestMediaMode, PeerId};
use crate::{mesh::Mesh, wire::{stream, voice_flags, Voice}};
use makepad_opus::{Bandwidth, Channels, Decoder, Encoder, EncoderConfig, FrameSize};
use makepad_teamtalk::{jitter::{JitterRing, Playout}, PlayoutConfig};
use std::collections::{BTreeMap, VecDeque};

const FRAME: usize = FrameSize::Ms20 as usize;
const TICK_US: u64 = 20_000;
type Pcm = [f32; FRAME];

struct BridgeEncoder {
    opus: Box<Encoder>,
    seq: u32,
    restart: bool,
    payload: [u8; VOICE_PAYLOAD],
}

impl BridgeEncoder {
    fn new(seq: u32) -> Self {
        Self { opus: Box::new(Encoder::new(EncoderConfig { channels: Channels::Mono,
            bandwidth: Bandwidth::Full, frame: FrameSize::Ms20, bitrate: 32_000 })),
            seq, restart: true, payload: [0; VOICE_PAYLOAD] }
    }

    fn encode(&mut self, pcm: &Pcm, voiced: bool, capture_us: u64) -> Voice<'_> {
        let seq = self.seq;
        self.seq = seq.wrapping_add(1);
        let (flags, len) = if voiced {
            let start = std::mem::take(&mut self.restart);
            if start { self.opus.reset(); }
            (if start { voice_flags::TALK_START } else { 0 }, self.opus.encode(pcm, &mut self.payload))
        } else {
            self.restart = true;
            (voice_flags::SILENT, 0)
        };
        Voice { seq, flags, capture_us, payload: &self.payload[..len] }
    }
}

struct Input {
    playout: Playout,
    pcm: Pcm,
    voiced: bool,
    mode: Option<GuestMediaMode>,
}

impl Input {
    fn new() -> Self {
        Self { playout: Playout::new(PlayoutConfig { default_frame: FRAME, ..Default::default() }),
            pcm: [0.; FRAME], voiced: false, mode: None }
    }
}

/// Only legacy guests participate in host-side mix-minus. A mesh downlink carries the mic
/// even before its first inbound packet, when the recipient has no playout entry yet.
fn mix(local: &(Pcm, bool, u64), inputs: &BTreeMap<PeerId, Input>, recipient: Option<(PeerId, GuestMediaMode)>) -> (Pcm, bool) {
    if matches!(recipient, Some((_, GuestMediaMode::DirectMesh))) { return (local.0, local.1) }
    let (mut pcm, mut voiced, _) = *local;
    for (&id, input) in inputs {
        let include = match recipient {
            None => input.mode == Some(GuestMediaMode::HostBridged),
            Some((guest, _)) => guest != id && input.mode != Some(GuestMediaMode::DirectMesh),
        };
        if input.voiced && include {
            for (dst, sample) in pcm.iter_mut().zip(&input.pcm) { *dst += sample; }
            voiced = true;
        }
    }
    for sample in &mut pcm { *sample = sample.clamp(-1., 1.); }
    (pcm, voiced)
}

#[derive(Default)]
pub(super) struct VoiceBridge {
    local_decoder: Option<Box<Decoder>>,
    local_queue: VecDeque<(Pcm, bool, u64)>,
    playouts: BTreeMap<PeerId, Input>,
    guest_encoders: BTreeMap<PeerId, BridgeEncoder>,
    desktop_encoder: Option<BridgeEncoder>,
    pub next_tick_us: Option<u64>,
}

impl VoiceBridge {
    pub fn start(&mut self, now: u64) {
        if self.next_tick_us.is_none() {
            self.next_tick_us = Some(now);
            self.local_queue = VecDeque::with_capacity(4);
            self.local_decoder = Some(Box::new(Decoder::new(Channels::Mono)));
        }
    }

    pub fn forget(&mut self, id: PeerId) {
        self.playouts.remove(&id);
        self.guest_encoders.remove(&id);
    }

    pub fn reset_local(&mut self) {
        self.local_queue.clear();
        if let Some(decoder) = &mut self.local_decoder { decoder.reset(); }
    }

    pub fn push(&mut self, voice: &Voice<'_>) {
        let decoder = self.local_decoder.as_mut().unwrap();
        let mut pcm = [0.; FRAME];
        if voice.flags & voice_flags::TALK_START != 0 { decoder.reset(); }
        let voiced = voice.flags & voice_flags::SILENT == 0 && decoder.decode(voice.payload, &mut pcm) == Ok(FRAME);
        if self.local_queue.len() == 4 { self.local_queue.pop_front(); }
        self.local_queue.push_back((pcm, voiced, voice.capture_us));
    }

    pub fn tick<'a>(&mut self, now: u64, next_seq: &mut u32, mesh: &mut Mesh<PeerId>,
        peers: impl Iterator<Item = (PeerId, Option<GuestMediaMode>, Option<&'a JitterRing>)> + Clone, out: &mut Vec<(PeerId, Vec<u8>)>) {
        let Some(mut at) = self.next_tick_us else { return };
        if at > now { return; }
        self.playouts.retain(|id, _| peers.clone().any(|(p, mode, ring)|
            p == *id && mode != Some(GuestMediaMode::DirectMesh) && ring.is_some()));
        self.guest_encoders.retain(|id, _| peers.clone().any(|(p, guest, _)| p == *id && guest.is_some()));
        if now.saturating_sub(at) > 100_000 { at = now; }
        for _ in 0..2 {
            if at > now { break; }
            let local = self.local_queue.pop_front().unwrap_or(([0.; FRAME], false, at));
            for (id, guest, ring) in peers.clone() {
                // Host playback has its own ring. A direct guest never contributes to a remote mix.
                if guest == Some(GuestMediaMode::DirectMesh) { continue }
                let Some(ring) = ring else { continue };
                let input = self.playouts.entry(id).or_insert_with(Input::new);
                input.mode = guest;
                input.voiced = input.playout.wants_render(ring);
                if input.voiced { input.playout.render(ring, 48_000., &mut input.pcm); }
                else { input.pcm.fill(0.); }
            }
            let mut desktops = peers.clone().filter(|(_, mode, _)| mode.is_none()).peekable();
            if desktops.peek().is_some() {
                let (pcm, voiced) = mix(&local, &self.playouts, None);
                let encoder = self.desktop_encoder.get_or_insert_with(|| BridgeEncoder::new(*next_seq));
                let frame = encoder.encode(&pcm, voiced, local.2);
                for (id, _, _) in desktops {
                    if let Ok(d) = mesh.peer(&id).unwrap().send_voice(now, stream::VOICE, &frame, voiced) { out.push((id, d)); }
                }
            } else { self.desktop_encoder = None; }
            for (id, mode) in peers.clone().filter_map(|(id, mode, _)| Some((id, mode?))) {
                let (pcm, voiced) = mix(&local, &self.playouts, Some((id, mode)));
                let encoder = self.guest_encoders.entry(id).or_insert_with(|| BridgeEncoder::new(*next_seq));
                let frame = encoder.encode(&pcm, voiced, local.2);
                if let Ok(d) = mesh.peer(&id).unwrap().send_voice(now, stream::VOICE, &frame, voiced) { out.push((id, d)); }
            }
            *next_seq = next_seq.wrapping_add(1);
            at += TICK_US;
        }
        self.next_tick_us = Some(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(sample: f32, guest: bool) -> Input {
        Input { pcm: [sample; FRAME], voiced: true, mode: guest.then_some(GuestMediaMode::HostBridged), ..Input::new() }
    }

    #[test]
    fn voice_bridge_mix_minus_excludes_each_guest_own_voice() {
        let local = ([0.125; FRAME], true, 0);
        let mut inputs = BTreeMap::from([(1, input(0.25, true)), (2, input(-0.5, true)), (3, input(0.0625, false))]);
        assert_eq!(mix(&local, &inputs, Some((1, GuestMediaMode::HostBridged))), ([-0.3125; FRAME], true));
        assert_eq!(mix(&local, &inputs, Some((2, GuestMediaMode::HostBridged))), ([0.4375; FRAME], true));
        inputs.retain(|id, _| *id == 1);
        assert_eq!(mix(&([0.; FRAME], false, 0), &inputs, Some((1, GuestMediaMode::HostBridged))), ([0.; FRAME], false));
    }

    #[test]
    fn voice_bridge_mixed_modes_keep_direct_mesh_out_of_legacy_downlinks() {
        let local = ([0.125; FRAME], true, 0);
        let mut inputs = BTreeMap::from([(1, input(0.25, true)), (2, input(-0.5, true)), (3, input(0.0625, true))]);
        for id in [1, 2] { inputs.get_mut(&id).unwrap().mode = Some(GuestMediaMode::DirectMesh); }
        for id in [1, 2, 4] {
            assert_eq!(mix(&local, &inputs, Some((id, GuestMediaMode::DirectMesh))), (local.0, true));
            assert_eq!(mix(&([0.; FRAME], false, 0), &inputs, Some((id, GuestMediaMode::DirectMesh))), ([0.; FRAME], false));
        }
        assert_eq!(mix(&local, &inputs, Some((3, GuestMediaMode::HostBridged))), (local.0, true));
        assert_eq!(mix(&local, &inputs, None), ([0.1875; FRAME], true));
    }

    #[test]
    fn voice_bridge_desktop_mix_excludes_other_desktop_peers() {
        let local = ([0.125; FRAME], true, 0);
        let inputs = BTreeMap::from([(1, input(0.25, true)), (2, input(0.5, false)), (3, input(-0.75, false))]);
        assert_eq!(mix(&local, &inputs, None), ([0.375; FRAME], true));
        assert_eq!(mix(&([0.875; FRAME], true, 0), &inputs, None), ([1.; FRAME], true));
    }
}
