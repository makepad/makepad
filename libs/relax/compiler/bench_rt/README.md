# Relax developer benchmarks

Run the scorecard from a Makepad checkout with Python 3, the workspace Rust toolchain, and the dependencies already available offline. The runner builds the checkout’s release Makepad CLI and the native benchmark using the repository’s host CPU flags. Set `MAKEPAD_BIN` to use a particular prebuilt CLI. Run measurements through a drained devhub lease.

```sh
makepad devhub run jitprof timed --cost medium --native "Relax developer benchmark" --keep /tmp/relax-results -- \
  sh -c 'python3 libs/relax/compiler/bench_rt/suite.py --pillar all --out "$DEVHUB_KEEP/results.json"'
```

The runner prints Markdown and optionally writes JSON. For a short run or a comparison on the same host and profile:

```sh
python3 libs/relax/compiler/bench_rt/suite.py --pillar runtime,warmup --quick --out quick.json
python3 libs/relax/compiler/bench_rt/suite.py --pillar check --quick --vs-cargo --out check.json
python3 libs/relax/compiler/bench_rt/suite.py --pillar runtime,warmup --quick --compare quick.json --out next.json
```

* **Runtime.** Each engine runs one process per kernel with the same inputs. The reported time is the fastest of ten calls after seven seconds of warmup (quick mode uses three calls after 800 ms and retries Relax with seven seconds if the named kernel has not reached O3). The runner compares decimal `u64` checksums exactly, ranks Relax/LLVM from largest to smallest, and reports the median and geometric mean for the legacy 30 and the full 36. A group needs every checksum to match. The O3 column records whether the JIT reported installation of the named kernel. Inlined functions can execute optimized code in a caller. Short warmup is a smoke check; use the default for performance baselines.
* **Warmup.** Each of six representative kernels starts in a fresh Relax process with the persistent cache disabled. The first timed invocation includes lazy work done in that call. Process wall time also includes startup before the first invocation. The steady estimate is the median of the last ten calls (all calls for shorter curves). Calls-to-steady is the one-based **end** of the first rolling three-call window with median at most 1.25 times steady. For one or two calls the window uses all calls. Time-to-steady sums the timed calls through that index. Zero denotes no qualifying window. P95 and p99 use nearest rank across all calls, and maximum hitch excludes call one. The default is 60 calls, quick mode uses 12. O3 builds count successful installations, with discarded attempts and off-owner optimizations reported separately. Counters come from the same process; the rate is shared hits divided by shared hits plus bodies simplified, and is absent when there were no lookups.
* **Check.** Each package starts with its own empty cache in a private source copy. Measurements cover cold, warm, one added statement in a leaf body, and one added statement in a direct dependency. The dependency change is relative to the leaf-edited state, so each edit step changes exactly one line. All edits are restored and the copy is removed on exit. The regular run also checks each package with Relax’s `--workspace`, checking the workspace crates it reaches. Optional Cargo runs use separate target directories and the same edit sequence. Cargo’s `--workspace` selects the entire Cargo workspace. A cold run here means fresh tool caches, not a flushed OS page cache.
* **Memory.** Independent cache directories isolate one-job and default-job checks. The widget library tests run cold and warm (a named image-decoder test in quick mode). On macOS the timer runs the same library harness that `makepad test --lib` launches, so physical footprint belongs to the process executing the tests. The `shape` workload starts with Relax’s cache off. Separate traced runs of the test and `shape` collect exclusive per-phase CPU, including borrow checking, register allocation and emission, without charging the trace buffers to the peak-memory run. Only counters actually emitted by the tool are reported.

Wall time includes child creation and shutdown. CPU utilization is summed user and system CPU divided by elapsed time and can exceed 100%. RSS and macOS peak physical footprint come from the host’s `/usr/bin/time` and are reported in MiB. On Linux nodes without GNU time, the runner collects per-child CPU time and peak RSS directly with `wait4`. RSS is the OS high-water value, not the sum of simultaneous child RSS. For optional Cargo checks, macOS physical footprint covers the Cargo driver and RSS includes child high-water marks. Missing platform counters are omitted. Changes above 5% in elapsed/CPU time, memory or runtime ratio, and drops above 5% in preparation hit rate are flagged; hardware and run-to-run variation matter. Checksums remain strings in JSON so readers retain all 64 bits. Failed commands, missing baseline measurements, checksum mismatches and flagged regressions return nonzero. A devhub yield request stops at the next step boundary and saves a partial scorecard marked `yielded`.

## Kernel selection

From this directory, pass arguments after the package separator. The native `relax-bench-rt` executable accepts the same arguments.

```sh
makepad run --no-live relax-bench-rt -- --list
makepad run --no-live relax-bench-rt -- --only-legacy
makepad run --no-live relax-bench-rt -- sparse_lu_newton json_ast_walk
makepad run --no-live relax-bench-rt -- --warmup-curve --iters 60 shape
```

| Domain kernel | Work per invocation |
|---|---|
| `sparse_lu_newton` | Transient RC ladder with nonlinear diode stamps, Newton iterations, CSR LU and triangular solves |
| `sdf_dual_contour` | Seven offset 24³ grids, CSG distances, edge normals and regularized QEF vertices |
| `audio_dsp_synth` | 4,096 stereo frames, 16 oversampled band-limited voices, ADSR, biquads, parallel feedback combs and all-pass reverb |
| `ui_draw_batch` | 36 frames of 2,000-node flex layout, hierarchical clip rectangles, rounded-quad instance packing and z/material batching |
| `crdt_log_fold` | 10,000 two-parent causal events, topological delivery at 16 replicas, last-writer-wins updates and indexed reads with a convergence check |
| `json_ast_walk` | Strict JSON lexing and recursive descent over 5,600 nested records, Unicode escape decoding, numeric parsing, arena construction and a typed traversal |

The original `run.py` also discovers all 36 kernels. Its historical command line and the legacy workload bodies are unchanged.
