//! Read a stopped Stage-2 GPU trace. Only publish a complete, consistent snapshot.
use super::{probe_rpc_on_port, CdcIo, Result, Write};
use std::fmt;

pub(super) const PREFIX: &[u8; 6] = b"mkgpu1";
const MAGIC: &[u8; 8] = b"mkgpu001";
const HEADER_BYTES: usize = MAGIC.len() + 5 * 8;
const ROW_BYTES: usize = 20 * 8;

fn words<const N: usize>(bytes: &[u8]) -> [u64; N] {
    debug_assert_eq!(bytes.len(), N * 8);
    std::array::from_fn(|i| u64::from_le_bytes(bytes[i * 8..][..8].try_into().unwrap()))
}

pub(super) fn dump(port: &mut impl CdcIo, out: &mut impl Write) -> Result<()> {
    let mut request = [0; 14];
    request[..PREFIX.len()].copy_from_slice(PREFIX);
    let mut cursor = 0u64;
    let mut snapshot = None;
    let mut rows = Vec::new();
    loop {
        request[PREFIX.len()..].copy_from_slice(&cursor.to_le_bytes());
        let reply = probe_rpc_on_port(port, &request)?;
        if !reply.starts_with(MAGIC) || reply.len() < HEADER_BYTES || (reply.len() - HEADER_BYTES) % ROW_BYTES != 0 {
            return Err(format!("invalid mkgpu001 reply ({} bytes)", reply.len()));
        }
        let header = words(&reply[MAGIC.len()..HEADER_BYTES]);
        let [start, elapsed, oldest, next, running] = header;
        match running {
            0 => (),
            1 => return Err("GPU trace is running, stop it with trace <device> off first".into()),
            _ => return Err("invalid GPU trace running flag".into()),
        }
        if start == 0 {
            return Err("no GPU trace captured".into());
        }
        if oldest == 0 || oldest > next {
            return Err("invalid GPU trace sequence range".into());
        }
        if *snapshot.get_or_insert(header) != header {
            return Err("GPU trace changed during download".into());
        }
        if cursor == 0 { cursor = oldest; }
        let page = reply[HEADER_BYTES..].chunks_exact(ROW_BYTES);
        if cursor < oldest || cursor > next || page.len() as u64 > next - cursor {
            return Err("GPU trace page out of range".into());
        }
        if page.len() == 0 && cursor < next {
            return Err(format!("GPU trace made no progress at sequence {cursor}"));
        }
        for bytes in page {
            write_row(&mut rows, cursor, words(bytes))?;
            cursor += 1;
        }
        if cursor == next {
            writeln!(out, concat!(
                r#"{{"type":"meta","schema":"mkgpu001","schema_version":1,"running":false,"clock":"hal_monotonic_ns","#,
                r#""capture_start_ns":{},"elapsed_ns":{},"oldest_sequence":{},"next_sequence_exclusive":{},"#,
                r#""lost_rows":{},"row_count":{},"gpu_time_ns":null,"occupancy_pct":null}}"#,
            ), start, elapsed, oldest, next, oldest - 1, next - oldest)
                .and_then(|_| out.write_all(&rows)).map_err(|e| e.to_string())?;
            return Ok(());
        }
    }
}

struct Ns(u64);

impl fmt::Display for Ns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            0 => f.write_str("null"),
            ns => ns.fmt(f),
        }
    }
}

fn write_row(out: &mut impl Write, sequence: u64, row: [u64; 20]) -> Result<()> {
    // Field names and strings are fixed here. Never expose the unused words in a row.
    macro_rules! record {
        ($kind:literal, $($field:ident = $value:expr),+ $(,)?) => {
            writeln!(out, concat!("{{\"type\":\"", $kind, "\",\"sequence\":{}",
                $(",\"", stringify!($field), "\":{}",)+ "}}"), sequence, $($value,)+)
        };
    }
    match row[0] {
        1 => record!("pass",
            pass_id = row[1], session = row[2], frame = row[3], target_index = row[4],
            target_gen = row[5], scanout = row[6] != 0, width = row[7], height = row[8],
            draw_count = row[9], record_start_ns = Ns(row[10]), queued_ns = Ns(row[11]),
            submit_begin_ns = Ns(row[12]), submit_return_ns = Ns(row[13]),
            ta_after_ns = Ns(row[14]), ta_by_ns = Ns(row[15]),
            frag_after_ns = Ns(row[16]), frag_by_ns = Ns(row[17]),
            retired_ns = Ns(row[18]), max_poll_gap_ns = Ns(row[19]),
            gpu_time_ns = "null", occupancy_pct = "null",
        ),
        2 => record!("draw",
            pass_id = row[1], draw_index = row[2], pipeline_index = row[3], pipeline_gen = row[4],
            instances = row[5], index_count = row[6], scissor_min_x = row[7], scissor_min_y = row[8],
            scissor_max_x = row[9], scissor_max_y = row[10],
            vertex_hash = format_args!("\"{:016x}\"", row[11]),
            fragment_hash = format_args!("\"{:016x}\"", row[12]),
        ),
        3 => {
            let stage = match row[2] {
                0 => "\"vertex\"",
                1 => "\"fragment\"",
                _ => return Err(format!("invalid GPU shader stage at sequence {sequence}")),
            };
            record!("shader",
                hash = format_args!("\"{:016x}\"", row[1]), stage = stage, registers = row[3],
                scratch_bytes = row[4], estimated_gpr_warps_per_core = row[5],
                body_bytes = row[6], instructions = row[7], waits = row[8],
                texture_samples = row[9], device_loads = row[10], branches = row[11],
                occupancy_pct = "null",
            )
        }
        4 => record!("stats", observed_ns = Ns(row[1]), stats_header_word = row[2], count = row[3]),
        5 => record!("texture_read",
            pass_id = row[1], draw_index = row[2], slot = row[3], texture_session = row[4],
            texture_index = row[5], texture_gen = row[6],
        ),
        6 => record!("batch",
            pass_id = row[1], batch_id = row[2], passes_in_batch = row[3],
            command_bytes = row[4], stamp_read_errors = row[5], doorbell_deferred = row[6] != 0,
        ),
        other => return Err(format!("unknown GPU trace record {other} at sequence {sequence}")),
    }.map_err(|e| e.to_string())
}
