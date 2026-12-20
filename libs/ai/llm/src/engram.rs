//! Token-only suffix lookup for DeepSeek V4.1 Flash. Each layer owns one
//! host table, shared across sessions. Each session owns its suffix history.

use super::protocol::TokenPrefetchPayload;
use crate::Context;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};

pub const ENGRAM_LAYERS: [u32; 2] = [1, 14];
pub const HEADS_PER_ORDER: usize = 8;
pub const LOOKUPS: usize = 3 * HEADS_PER_ORDER;

/// Indexed by original token id. Dead tokens and BOS break the suffix chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompressedVocab {
    ids: Vec<Option<u32>>,
    size: u32,
}

impl CompressedVocab {
    /// Intern decoded pieces in token order. Pass None for dead pieces (including
    /// incomplete byte sequences). Supply the tokenizer's NFKC operation, e.g.
    /// `|s| makepad_js::normalized(s, true, true)`, returning None for unchanged text.
    /// Keep a space-only token distinct from an empty piece.
    pub fn from_pieces<S: AsRef<str>>(
        pieces: impl IntoIterator<Item = Option<S>>,
        bos: Option<u32>,
        mut nfkc: impl FnMut(&str) -> Option<String>,
    ) -> Self {
        let mut keys = HashMap::new();
        let mut ids = Vec::new();
        for (i, piece) in pieces.into_iter().enumerate() {
            let id = piece.as_ref().map(AsRef::as_ref)
                .filter(|s| !s.is_empty() && Some(i as u32) != bos).map(|s| {
                let normalized = nfkc(s);
                let lower = normalized.as_deref().unwrap_or(s).to_lowercase();
                let mut key = String::with_capacity(lower.len());
                for c in lower.chars() {
                    if !c.is_whitespace() {
                        key.push(c);
                    } else if !key.ends_with(' ') {
                        key.push(' ');
                    }
                }
                let next = keys.len() as u32;
                *keys.entry(key).or_insert(next)
            });
            ids.push(id);
        }
        Self { ids, size: keys.len() as u32 }
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    pub fn id(&self, token: u32) -> Option<u32> {
        self.ids.get(token as usize).copied().flatten()
    }
}

/// Layer-specific hash parameters come from the model. The row space is the
/// concatenation of 24 prime-sized partitions, ordered by (suffix length, head).
#[derive(Clone, Debug)]
pub struct EngramHash {
    layer: u32,
    multipliers: [u64; 4],
    primes: [u32; LOOKUPS],
    offsets: [usize; LOOKUPS],
    rows: usize,
    pad_id: u32,
}

impl EngramHash {
    /// Multipliers are ordered from the current token to the oldest token.
    pub fn new(
        layer: u32,
        multipliers: [u64; 4],
        primes: [u32; LOOKUPS],
        pad_id: u32,
    ) -> Result<Self, String> {
        if !ENGRAM_LAYERS.contains(&layer) || multipliers.iter().any(|m| m % 2 == 0) {
            return Err("invalid Engram layer or even hash multiplier".into());
        }
        let mut offsets = [0; LOOKUPS];
        let mut rows = 0usize;
        for (i, &p) in primes.iter().enumerate() {
            if p < 2 || (2..).take_while(|&d| d <= p / d).any(|d| p % d == 0) {
                return Err(format!("Engram head {i} has non-prime modulus {p}"));
            }
            offsets[i] = rows;
            rows = rows.checked_add(p as usize).ok_or("Engram row count overflow")?;
        }
        Ok(Self { layer, multipliers, primes, offsets, rows, pad_id })
    }

    pub fn layer(&self) -> u32 {
        self.layer
    }

    pub fn row_count(&self) -> usize {
        self.rows
    }

    fn rows_for(&self, suffix: [Option<u32>; 4]) -> [usize; LOOKUPS] {
        let mut rows = self.offsets;
        let mut hash = 0u64;
        for (i, token) in suffix.into_iter().enumerate() {
            hash ^= u64::from(token.unwrap_or(self.pad_id)).wrapping_mul(self.multipliers[i]);
            if i > 0 {
                for head in (i - 1) * HEADS_PER_ORDER..i * HEADS_PER_ORDER {
                    rows[head] += (hash % u64::from(self.primes[head])) as usize;
                }
            }
        }
        rows
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EngramHistory {
    previous: [Option<u32>; 3],
    next: Option<(u64, u32)>,
}

impl EngramHistory {
    /// Start a new suffix after a session change, a gap, BOS or a dead token.
    /// Caller can snapshot this value to roll back speculative decoding.
    pub fn push(
        &mut self,
        token: TokenPrefetchPayload,
        vocab: &CompressedVocab,
        hash: &EngramHash,
    ) -> [usize; LOOKUPS] {
        let id = vocab.id(token.token_id);
        if id.is_none() || self.next != Some((token.session_id, token.seq_pos)) {
            self.previous = [None; 3];
        }
        let [a, b, c] = self.previous;
        self.previous = [id, a, b];
        self.next = token.seq_pos.checked_add(1).map(|p| (token.session_id, p));
        hash.rows_for([id, a, b, c])
    }
}

/// Apply the random-access hint to the pages covering this tensor only.
#[cfg(unix)]
fn advise_random(region: &crate::MappedRegion, offset: usize, len: usize) -> Result<(), String> {
    use std::ffi::{c_int, c_void};
    extern "C" {
        fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
    }
    const MADV_RANDOM: c_int = 1;
    let page = crate::MappedRegion::page_size().ok_or("missing mmap page size")?;
    let bytes = &region.as_slice()[offset - offset % page..offset + len];
    // SAFETY: the live read-only mapping covers this page-aligned slice.
    // MADV_RANDOM only changes the kernel's read-ahead policy.
    let result = unsafe { madvise(bytes.as_ptr() as *mut c_void, bytes.len(), MADV_RANDOM) };
    if result != 0 {
        return Err(format!("Engram MADV_RANDOM failed: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

struct Gather {
    rows: [usize; LOOKUPS],
    reply: SyncSender<Result<Vec<f32>, String>>,
}

/// The receiver yields concatenated, dequantized rows in projection input order.
pub struct PrefetchTicket {
    pub token: TokenPrefetchPayload,
    pub result: Receiver<Result<Vec<f32>, String>>,
}

/// One long-lived gather worker per mapped table. Dropping the sender closes
/// the queue, allowing outstanding requests to drain before the mapping drops.
pub struct EngramPrefetcher {
    hash: EngramHash,
    sender: SyncSender<Gather>,
}

impl EngramPrefetcher {
    /// Share only the table's mapping, leaving the model arena on its owner.
    /// Size the request queue for the scheduler's in-flight window.
    pub fn new(
        model: &Context,
        name: &str,
        hash: EngramHash,
        queue_depth: usize,
    ) -> Result<Self, String> {
        let table = model.get_host_tensor(name).ok_or_else(|| format!("missing host table {name}"))?;
        if queue_depth == 0 || table.n_rows < hash.row_count() {
            return Err("empty prefetch queue or insufficient Engram rows".into());
        }
        let region = model.ro_regions()[table.ro_region_index].clone();
        #[cfg(unix)]
        advise_random(&region.region, table.region_offset, table.size_bytes)?;
        let mut ctx = Context::new_with_ro_regions(vec![region], 0)?;
        ctx.register_host_mmap_tensor(
            name, table.ty, table.n_dims, &table.ne[..table.n_dims], 0, table.region_offset,
        )?;
        let name = name.to_owned();
        let (sender, jobs) = mpsc::sync_channel::<Gather>(queue_depth);
        std::thread::Builder::new().name(format!("engram-{}", hash.layer())).spawn(move || {
            for job in jobs {
                // A cancelled or rolled-back session can drop its ticket.
                let _ = job.reply.send(ctx.gather_host_rows_f32(&name, &job.rows));
            }
        }).map_err(|e| e.to_string())?;
        Ok(Self { hash, sender })
    }

    /// Nonblocking. On a full queue return None without advancing history.
    /// Keep the token and retry after consuming an earlier ticket.
    pub fn try_prefetch(
        &self,
        history: &mut EngramHistory,
        vocab: &CompressedVocab,
        token: TokenPrefetchPayload,
    ) -> Result<Option<PrefetchTicket>, String> {
        let mut next = *history;
        let rows = next.push(token, vocab, &self.hash);
        let (reply, result) = mpsc::sync_channel(1);
        match self.sender.try_send(Gather { rows, reply }) {
            Ok(()) => {
                *history = next;
                Ok(Some(PrefetchTicket { token, result }))
            }
            Err(TrySendError::Full(_)) => Ok(None),
            Err(TrySendError::Disconnected(_)) => Err("Engram gather worker stopped".into()),
        }
    }
}

/// CPU reference for the projected Engram key/value gate. The collapsed
/// context, key and value are [T, d], streams are [T, 4, d] in row-major order.
pub fn engram_gate_inject_f32(
    h: &[f32],
    key: &[f32],
    value: &[f32],
    q_norm: &[f32],
    k_norm: &[f32],
    post: &[f32; 4],
    streams: &mut [f32],
) -> Result<(), String> {
    let d = q_norm.len();
    if d == 0 || k_norm.len() != d || h.len() % d != 0 || key.len() != h.len()
        || value.len() != h.len() || h.len().checked_mul(4) != Some(streams.len())
    {
        return Err("incompatible Engram gate dimensions".into());
    }
    let inv_rms = |x: &[f32]| {
        (x.iter().map(|v| v * v).sum::<f32>() / d as f32 + 1e-20).sqrt().recip()
    };
    for (t, q) in h.chunks_exact(d).enumerate() {
        let k = &key[t * d..][..d];
        let v = &value[t * d..][..d];
        let (iq, ik) = (inv_rms(q), inv_rms(k));
        let dot = (0..d).map(|i| (q[i] * iq * q_norm[i]) * (k[i] * ik * k_norm[i])).sum::<f32>();
        let gate = (1.0 + (-dot / (d as f32).sqrt()).exp()).recip();
        for (s, &gain) in post.iter().enumerate() {
            let row = &mut streams[(t * 4 + s) * d..][..d];
            for i in 0..d {
                row[i] += gate * gain * v[i];
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMES: [u32; LOOKUPS] = [
        5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43,
        47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97, 101,
    ];

    fn vocab() -> CompressedVocab {
        CompressedVocab::from_pieces(
            [Some("<bos>"), Some("a"), Some("B"), Some("c"), Some("D"), None],
            Some(0), |_| None,
        )
    }

    fn token(seq_pos: u32, token_id: u32) -> TokenPrefetchPayload {
        TokenPrefetchPayload { session_id: 7, step_id: 3, seq_pos, token_id }
    }

    #[test]
    fn compress_in_token_order_with_unicode_case_and_spaces() {
        let pieces = [
            Some("É  X"), Some("é\t\nx"), Some("Ｂ"), Some("b"), Some("\u{a0} "),
            Some(" "), Some(""), None, Some(" x"), Some("x"),
        ];
        let build = || CompressedVocab::from_pieces(
            pieces, None, |s| (s == "Ｂ").then(|| "B".into()),
        );
        let v = build();
        assert_eq!(v, build());
        assert_eq!(v.size(), 5);
        assert_eq!(v.ids, [Some(0), Some(0), Some(1), Some(1), Some(2), Some(2),
            None, None, Some(3), Some(4)]);
        assert_eq!(v.id(u32::MAX), None);
    }

    #[test]
    fn each_suffix_selects_eight_independent_prime_partitions() {
        let v = vocab();
        for layer in ENGRAM_LAYERS {
            let hash = EngramHash::new(layer, [3, 5, 7, 9], PRIMES, 4).unwrap();
            let mut history = EngramHistory::default();
            let mut rows = [0; LOOKUPS];
            for i in 0..4 {
                rows = history.push(token(i, 4 - i), &v, &hash);
            }
            // Current to oldest compressed IDs are [0, 1, 2, 3].
            let expected = [5, 5 ^ 14, 5 ^ 14 ^ 27];
            let mut base = 0;
            for (i, &p) in PRIMES.iter().enumerate() {
                assert_eq!(rows[i], base + expected[i / 8] % p as usize);
                base += p as usize;
            }
            assert_eq!(hash.row_count(), base);
            for reset in [0, 5, u32::MAX] {
                let mut h = history;
                h.push(token(4, reset), &v, &hash);
                let mut fresh = EngramHistory::default();
                assert_eq!(h.push(token(5, 2), &v, &hash), fresh.push(token(5, 2), &v, &hash));
            }
            let mut fresh = EngramHistory::default();
            assert_eq!(history.push(token(7, 1), &v, &hash), fresh.push(token(7, 1), &v, &hash));
        }
        let mut bad = PRIMES;
        bad[23] = 49;
        assert!(EngramHash::new(1, [1; 4], bad, 0).is_err());
    }

    #[test]
    fn full_queue_preserves_suffix_for_retry() {
        let (sender, jobs) = mpsc::sync_channel(1);
        let hash = EngramHash::new(14, [1, 3, 5, 7], PRIMES, 4).unwrap();
        let worker = EngramPrefetcher { sender, hash };
        let mut history = EngramHistory::default();
        let v = vocab();
        let submit = |h: &mut EngramHistory, pos| worker.try_prefetch(h, &v, token(pos, pos + 1)).unwrap();
        assert!(submit(&mut history, 0).is_some());
        assert!(submit(&mut history, 1).is_none());
        assert_eq!(history.next, Some((7, 1)));
        jobs.try_recv().unwrap();
        assert!(submit(&mut history, 1).is_some());
        assert_eq!(history.previous, [Some(1), Some(0), None]);
    }

    #[cfg(unix)]
    #[test]
    fn async_prefetch_gathers_only_requested_host_mmap_rows() {
        use crate::{MappedRegion, TensorType};
        use std::io::Write;
        use std::sync::Arc;
        use std::time::Duration;

        let hash = EngramHash::new(14, [3, 5, 7, 9], PRIMES, 4).unwrap();
        let rows = hash.row_count();
        let path = std::env::temp_dir().join(format!("engram-{}.bin", std::process::id()));
        let mut file = std::fs::File::create_new(&path).unwrap();
        let values: Vec<u8> = (0..rows * 2).flat_map(|i| (i as f32).to_le_bytes()).collect();
        file.write_all(&[0; 32]).unwrap();
        file.write_all(&values).unwrap();
        drop(file);
        let region = MappedRegion::map_file(&path);
        std::fs::remove_file(path).unwrap();
        let mut ctx = Context::new_with_ro_regions(Vec::new(), 0).unwrap();
        let index = ctx.add_host_ro_region(Arc::new(region.unwrap()), None);
        ctx.register_host_mmap_tensor("table", TensorType::F32, 2, &[2, rows as i64], index, 32).unwrap();
        assert_eq!(ctx.ro_split(), 0);
        let worker = EngramPrefetcher::new(&ctx, "table", hash.clone(), 2).unwrap();
        drop(ctx);
        let mut h = EngramHistory::default();
        let mut reference = h;
        let v = vocab();
        let tickets = [token(0, 1), token(1, 2)].map(|t| {
            worker.try_prefetch(&mut h, &v, t).unwrap().unwrap()
        });
        drop(worker);
        for ticket in tickets {
            let expected = reference.push(ticket.token, &v, &hash);
            let actual = ticket.result.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
            assert_eq!(actual.len(), 2 * LOOKUPS);
            for (i, row) in expected.into_iter().enumerate() {
                assert_eq!(&actual[2*i..2*i+2], &[(2*row) as f32, (2*row+1) as f32]);
            }
        }
    }

    #[test]
    fn gate_matches_independent_double_precision_reference() {
        let h = [2.0, -3.0, 0.0, 0.0, 1e-10, -1e-10];
        let k = [-1.0, 3.0, -2.0, 1.0, 1e-10, 1e-10];
        let v = [0.4, -0.3, 2.0, 1.0, -1.0, 8.0];
        let qn = [1.5, 0.25];
        let kn = [0.5, 1.25];
        let post = [-1.0, 0.0, 0.5, 1.25];
        let mut streams = [0.75; 24];
        engram_gate_inject_f32(&h, &k, &v, &qn, &kn, &post, &mut streams).unwrap();
        for t in 0..3 {
            let i = t * 2;
            let rms = |x: &[f32]| {
                ((f64::from(x[i]).powi(2) + f64::from(x[i+1]).powi(2)) / 2.0 + 1e-20).sqrt()
            };
            let dot: f64 = (0..2).map(|c| {
                f64::from(h[i+c]) * f64::from(k[i+c]) * f64::from(qn[c]) * f64::from(kn[c])
            }).sum();
            let alpha = 1.0 / (1.0 + (-dot / (rms(&h) * rms(&k) * 2.0f64.sqrt())).exp());
            for s in 0..4 {
                for c in 0..2 {
                    let want = 0.75 + alpha * f64::from(post[s]) * f64::from(v[i+c]);
                    assert!((f64::from(streams[8*t + 2*s + c]) - want).abs() < 1e-6);
                }
            }
        }
        assert!(engram_gate_inject_f32(&h, &k, &v, &qn, &kn, &post, &mut streams[..23]).is_err());
    }
}
