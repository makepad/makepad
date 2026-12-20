# Profiling the MakepadOS Apple GPU driver

The Stage-2 USB trace can connect window manager and application passes to
the shader binaries and textures they used. Build the kernel, AGX resident
and `apple-img` with GPU trace v1. Use the [USB console](hw/apple/usb-c-and-el2.md)
for one command at a time. Close the serial log reader before recording.

```sh
apple-img trace "$DEV" on
# Exercise the UI for a short interval.
apple-img trace "$DEV" off
apple-img trace "$DEV" gpu > gpu.jsonl
apple-img trace "$DEV" dump > system.txt
```

Use the `interval_us` rows in the system dump to check frame pacing. Each
column counts gaps up to and including the corresponding upper bound. The
last column counts larger gaps. Each input batch contributes one timestamp
regardless of how many axes changed. The first timestamp has no gap.

Compare `input` at kernel publication with `consumed` at the PAL read,
`scanout` at the renderer's handoff, `display` at HDMI submission and
`displayed` at the controller's displayed completion. `encode` tracks
completed encoder work. These are separate clocks of activity. A quiet
desktop can legitimately skip refreshes. Use continuous motion when
comparing their distributions. A completion records host observation and
does not measure the monitor's pixel response.

For a long `service` gap, compare the stage durations in `peak_us` and their
end times in `peak_at_us`. The `console` stage includes USB and maintenance,
`dcp` covers the display controller, and `devices` covers device polling and
input publication. The `sleep` duration includes scheduling delay before the
service thread runs again. A stage can also be preempted while it is running.
Compare its duration with the dispatch gap on the service CPU.

Starting a capture replaces the previous one. Stopping freezes the records
until the next capture or reboot. The kernel retains the latest 4096 records
in 640 KiB. Short captures help keep the beginning of a burst. The first
JSON object identifies the schema (`mkgpu001`), time window and number of
overwritten records (`lost_rows`). Inspect this before joining the other rows.
The USB reader checks each page against the first and rejects a changing
snapshot. A busy reply can also mean the last record is still being published.

## Reconstructing the work

1. Index `pass` by `pass_id`. Keep `session` and `frame` together. One
   submission can include several passes. Use `scanout` for direct display
   targets. A frame index alone is local to the submitting session.
2. Join each `draw` to its pass, then its `vertex_hash` and `fragment_hash` to
   the corresponding `shader` rows. The 16-digit hex IDs fingerprint the stage
   and code bytes. Repeated shader facts can be deduplicated. Scissor bounds
   describe a possible work area. They do not measure pixel coverage.
3. Join `texture_read` by pass and draw index. To find the last observed writer,
   match the texture session, index and generation with a previous offscreen
   pass's session, target index and generation. This works across child
   surfaces lent to the compositor. Missing writers can be uploads, cached
   results or work outside the capture.
4. Join `batch` by pass ID. Use `batch_id` to group overlapping submissions.
   Count their shared host time once. Check `doorbell_deferred` before using
   the submit return as a proxy for the device receiving work.
5. The `stats` row carries an opaque first word from a firmware statistics
   entry observed during traced work. Its meaning is unverified.

Only submitted passes that reached retirement while recording are emitted.
Clipped draws and cache hits skipped by the backend have no GPU work here.
Drop incomplete joins at either boundary. A stop can interrupt a group and
a wrapped trace may begin with a draw or shader row.

## Interpreting cost

All pass times are HAL monotonic nanoseconds. Compare durations in the same
time domain. The header records the kernel's capture start and elapsed time.
A missing time is `null`.

| Quantity | How to read it |
|---|---|
| CPU recording | `queued_ns - record_start_ns`, including any remaining packet construction |
| Queue delay | `submit_begin_ns - queued_ns`, including dependencies and display buffer availability |
| Host submission | `submit_return_ns - submit_begin_ns`, including mapping, commands and kicks |
| Tiler completion | Between `ta_after_ns` and `ta_by_ns` |
| Fragment completion | Between `frag_after_ns` and `frag_by_ns` |
| Observed batch latency | `retired_ns - submit_begin_ns`, including host and firmware scheduling |

Each stage has a per-slot completion stamp. A read below target supplies a
lower bound. A reached stamp or full retirement supplies the upper bound.
The first lower bound is the start of submission. Wide intervals, large
`max_poll_gap_ns` or `stamp_read_errors` limit attribution. Keep these records
separate from hardware timestamps. A gap between completions can include
firmware scheduling and host service delays.

Instruction, sample, wait and device-load counts are static properties of
one compiled stage. A vector read counts once. Branches and loops can change
execution counts. `estimated_gpr_warps_per_core` uses the G16G register tiers
in [the Apple9 hardware notes](../../docs/hw-specs/apple-m4-agx-g16g.md).
Actual active warps depend on the workload and other hardware resources.
Both `occupancy_pct` and `gpu_time_ns` stay null until validated hardware
counters are available. Never sum overlapping pass latencies as GPU busy time.
