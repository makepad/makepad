# Devhub workers on MakepadOS

The target is a MakepadOS host running MakepadOS jobs. A trusted agent on the
host owns the Devhub connection, leases, source objects and results. Each job
gets a private workspace and, for code supplied by a lane, a disposable
[isolated guest](isolated-workloads.md). Keep the desktop's shared address
space for trusted services. A source overlay alone cannot confine running code.

## What can be shared today

| Resource | Current implementation | Cost per additional job |
| --- | --- | --- |
| JIT sources | Devhub [mounts pinned RELAXGIT stores](../../libs/devhub/src/lease/relaxgit.rs) for the root and nested repositories. [Shipping](../../libs/devhub/src/lease/ship.rs) supplies edits, deletions and expected base blobs per lease. | Equal pins can run concurrently with separate edits. A [native tree](../../libs/devhub/src/lease/tree.rs) still needs an exclusive checkout and target. |
| Guest files | [CowOverlayFs](../arm64_softvm/src/dev/cow_fs.rs) flattens metadata once. Its `prepared_base()` handle opens clean overlays with matching content identity and durability, each with a separate reader. | One deletion flag per base inode, no file reads at creation. First write can copy a whole file. [Diff](../arm64_softvm/src/dev/cow_fs_diff.rs) still scans metadata. |
| Interpreted ARM64 RAM | A [SoftVM template](../arm64_softvm/src/snapshot/mod.rs) holds CPU and device state plus [shared 4 KiB pages](../arm64_softvm/src/ram.rs). A session checkpoint binds a particular workspace and open files. | Restore walks page slots, creates private translation and code caches, and copies shared pages on first write. This is separate from hardware VM memory. |

The `template_forks_share_only_the_pinned_workspace_base` test restores two
guests, checks that their metadata allocation is shared, and checks independent
edits, deletes, references and quotas. It uses in-memory readers. The
[agent VM backend](../../libs/agent_vm/src/softvm_backend.rs) still scans a host
directory on restore. Devhub needs a reader over immutable objects that binds
each file ID to its exact blob and keeps the objects alive through compaction.

## First native job

1. Keep the existing scheduler. Add a MakepadOS [capability report](../../libs/devhub/src/lease/caps.rs)
   and a typed library-test request alongside the [process launcher](../../libs/devhub/src/lease/exec.rs).
   Start with a reviewed, fixed `makepad-os-core` test and no external programs.
   Run it locally on a dedicated worker before enabling remote submissions.
   Report the lease ID, log, exit status and resource use. Exercise cancellation,
   expiry and restart recovery.
2. Resolve a lease to an immutable manifest of every repository pin, edit,
   file type, mode and deletion. The short `ship::source_id` is useful for
   receipts. Use a full digest over unambiguous records for the cache and reject
   unreadable inputs. Apply shipped edits before preparing the base. Fork each
   job from that base, never from another job's writes. MakepadOS already
   [reads Git packs](../jit_host/src/git_sync.rs). Give each job its own root
   without moving the booted system's `/src`.
3. Use a trusted, prebuilt Relax test runner inside the guest. Share verified
   read-only [JIT inputs](../jit_host/src/jit_cache.rs) keyed by source,
   target, toolchain, flags and host ABI. Keep scratch, new code, build outputs
   and secrets private. A guest cannot publish executable cache entries.
4. Return a diff for review. The [workspace gate](../../libs/agent_vm/src/cow_workspace_gate.rs)
   rechecks paths, hashes and executable changes at apply time. Apply approved
   changes at the trusted checkout and keep normal landing checks. Revoke
   handles, stop execution and discard remaining private state on lease end.

## Conditions for moving jobs

* **Isolation.** Snapshot before credentials, network connections or workspace
  mounts. Authenticate persisted templates and check the image binding.
  Refresh time, identity and guest randomness on restore. MakepadOS still
  [lacks a cryptographic entropy source](../arm64_softvm_host/src/host_entropy.rs).
  Deny network and device access by default. Check concurrent siblings for
  leaks through files, RAM, logs, caches and devices, including after a forced stop.
* **Hardware.** The [x86-64 VMM](../kernel/src/arch/x86_64/vmm.rs) has SVM/NPT
  and VMX/EPT paths. Its RAM mapping allocates fresh frames. ARM64 [VM calls](../kernel/src/arch/arm64/pal_arm64.rs)
  await a resident EL2 monitor. Hardware cloning needs read-only shared mappings,
  private copies for guest and host writes, translation invalidation and
  exclusion of writable DMA buffers. Queue jobs when resources are occupied.
* **Compatibility.** Keep jobs requiring shell commands, Cargo, Git processes,
  SDKs or real GPU backends on qualified workers until each dependency has a
  native replacement or a tested guest. An optional Linux ABI inside a guest
  can cover selected tools. A [Linux VM](terminal-linux.md) is a separate
  compatibility option. Track both separately from fully native coverage.
* **Parity and cost.** Replay identical pins, edits and tests on both workers.
  Compare verdicts, diffs and failure recovery. Measure queue time separately
  from source preparation, restore, first result, completion and teardown.
  Compare cold and warm median and p95, jobs per hour, bytes read, private RAM
  and dirty pages at increasing concurrency. Move each job class only after
  matching correctness, isolation and capacity on the intended hardware.
