# DevHub on MakepadOS

The resident [node](../relax_host/src/devhub_node.rs) runs trusted Relax jobs
and can also host [disposable Linux guests](../relax_host/src/devhub_vm.rs).
The shell and panel are clients of the fleet master. A machine can run either
role or both.

## Enable the client

1. Provision an existing fleet identity and root on each side. The master
   needs the administrator device credential bound to its LAN address. The
   client needs its own node credential. Keep the existing identity across
   updates. Follow the [fleet identity guide](../../tools/fleet-identity.md)
   for provisioning and revocations.
2. On the master, set `MAKEPAD_DEVHUB_CONTROL_LISTEN=<bound-ip>:<port>`
   and `MAKEPAD_DEVHUB_CONTROL_NODES=<credential-name>` in the service
   environment before starting the master. Use a private IPv4 address and
   an unused nonzero port, distinct from the node hub listener. The second
   setting accepts comma-separated signed names. An empty list authorizes
   only a verified administrator. Granting control to a node gives it the
   **same authority as the local control socket**, including job submission
   and hand-ins. Grant this only to trusted consoles. Ordinary workers need
   no grant.
3. On the client, set `MAKEPAD_DEVHUB_MASTER=<bound-ip>:<port>` before
   boot or set `master = <bound-ip>:<port>` in `/etc/devhub.conf`.
   The environment takes precedence. The resident uses an explicit
   `MAKEPAD_FLEET_DIR` or the first complete identity in `/etc/fleet` and
   `/secrets/fleet`. Keep `id.cred`, `id.key` and `root.pub` together and
   available at boot. Unlocking a vault later does not start the worker.
   The current MakepadOS socket interface supports IPv4 only.
   Set `enabled = off` for client-only operation. To also join as a worker,
   set `enabled = on` and provision `name = <worker-name>` explicitly.
   `MAKEPAD_DEVHUB_NODE_CONF` selects a different configuration file.
4. Open DevHub in the WM or run `devhub nodes` and `devhub ls` in
   `msh`. Check the reported master and the expected worker capabilities.
   The panel keeps the last view while reconnecting. A new connection
   verifies the bound administrator and presents a fresh certificate-bound
   fleet proof before using the usual remote services.

The network listener defaults to off. A listener configuration or bind error
leaves local control available and records a diagnostic. Removing the listener
setting or setting it to `off` disables it on the next master start. A desktop
client without an address keeps using the Unix socket. A configured address
never falls back to local control. MakepadOS requires an explicit address.

## Work from msh

Run `devhub help` for the supported options. Name a live lane registered on
the master. `DEVHUB_LANE` can supply a missing `--lane` and `DEVHUB_AGENT`
identifies the operator for accounting. The default agent is `msh`.

```text
devhub nodes
devhub ls
devhub check <lane> <pkg> --cost medium
devhub job wait <job-id>
devhub job result <job-id> --tail
devhub test <lane> <pkg> --live --lib --cost medium
devhub live start <app> --lane <lane> --cost medium
devhub live look <session-id> --lane <lane>
devhub live act <session-id> status --lane <lane>
devhub live stop <session-id> --lane <lane>
devhub land status
```

A check queues a job. A test returns the canonical CLI verdict.
Shell `live act` sends quoted text and UI arguments as one request.
Capture commands such as `grab`, `gseq` and `gq` save files on the master.
A live look displays the captured PNG and preserves any stale-frame
warning. With an older master it labels the path on the master. Interrupting a wait leaves
accepted work on the master. The hand-in form `devhub land rc-<lane>`
uses the registered worktree and the CLI's normal checks for paired branches.
Use `devhub land wait <id>` to follow an existing hand-in. Waits by branch
stay on the first selected ID. The client cannot change the landing rule
through the shell provider.

## Execution and accounting

| Work | Placement | What the scheduler reserves |
| --- | --- | --- |
| Trusted `makepad check`, `test`, `run` and live edits | Resident Relax domain with a pinned source view | Native resources and, when needed, a host renderer slot |
| Native toolchain, shell or explicit `lane=vm` | Linux build guest with no egress | The guest's fixed vCPU count and full physical reservation including overlays |
| `vm-gpu=venus` | A private clone with fresh virtual GPU state | The VM pool alone, with shared rendering on the host |
| `vm-gpu=exclusive` | A private boot with a qualified PCI device | The VM pool alone and exclusive ownership of an eligible adapter |

The scheduler checks each job against guest-visible `vm_cores` and
`vm_ram_gb`, then against physical node limits. The `vm_pool` report
separates the maximum slot count and per-lease reservation from current
readiness. Native renderer slots are independent. Cleanup holds the
reservation until the node confirms release. If a VM's actual held memory
is unknown, the scheduler conservatively reserves the full amount against
observed free RAM.

A Linux job that names no architecture runs on x86-64. Only an explicit
`--needs arch=aarch64` places it in an ARM64 node's guest, a job pinned to
that node included. Native domain jobs need no architecture. A host with
less than 24 GiB of RAM keeps one VM size whether or not a native domain
runs, so its template survives each native lease.

Both MakepadOS execution paths see the pinned files plus shipped edits.
A job with `--tree` can still use a private guest workspace. For scripts
and unnamed test batches that need `.git` or commit history, also pass
`--needs checkout=1`. This selects a worker with a Git worktree. Named
tests inherit the requirement from `package.metadata.makepad.test-tree`
in the pinned package, including one in a paired repository.

A native domain shares the host address space. Use only trusted inputs.
The [lease compiler](../../libs/relax/compiler/src/domain.rs) keeps its
own unit and can reuse verified read-only PoolV2 entries for compatible
unchanged inputs. Dirty or unproven inputs compile privately. Lease code
does not publish entries into the trusted cache. Domain retirement waits
for outstanding execution and pins before releasing that unit.

The [guest image guide](../tools/vm_img/README.md) lists the required
approved local inputs, reproducible packaging, staging, and diagnostic
checks. The VM presents its pinned workspace at `/src` with a guest-private
RAM overlay for generated files such as `Cargo.lock`. Each lease gets a
private copy-on-write target at `/target` and a scratch directory at `/lease`.
Only the scratch directory exchanges yields, messages, artifacts and kept
output with the host. A GPU lease must pass its guest render-node check
before it receives the workspace. Physical passthrough requires independent
DMA, interrupt, BAR, reset and state-erasure qualification. The synthetic
KVM device exercises that path without authorizing physical adapters.

## Qualifying a native worker in KVM

Use a Linux x86-64 DevHub worker with KVM, the installed bare-metal and
UEFI Rust targets and a clean pair of lane commits. Run the following in a
medium-cost native KVM lease with 12 GiB available. Keep the tool's Cargo
build on the host ABI. The bundle script selects the resident ABI itself.

```sh
export CARGO_NET_OFFLINE=true
export RUSTFLAGS="-D warnings"
cargo build --offline --release --manifest-path os/tools/kvm_devhub/Cargo.toml \
  --target-dir os/tools/kvm_devhub/target
os/tools/kvm_devhub/target/release/makepad-os-kvm-devhub
```

The [controller](../tools/kvm_devhub/src/main.rs) creates a disposable
two-member fleet, stages the production WM in a fresh Store and connects
to the guest's authenticated worker port through a loopback forward.
Discovery is off. The controller checks that the WM opened Makepad Shell
from the paired apps pack and that its domain reports a window. Look for
`KVM_DEVHUB_SHELL_PASS`. The first lease runs a test from a two-file Git
workspace.
The second must reuse the cached commit, apply a changed test, report a
distinct source identity and exit cleanly. A third lease holds a checked
live test open, waits for its verdict, ships the edit and verifies the new
verdict on the same domain. It then verifies an early test exit reports
failure and the next edit passes on that domain. Check for
`KVM_DEVHUB_DOMAIN_PASS`, `KVM_DEVHUB_RECOVERY_PASS` and `KVM_DEVHUB_LIVE_PASS`.
The last native lease runs a [small program](../tools/kvm_devhub/guest/program.rs).
It receives a gzip-compressed input and the same empty tar the master
sends by default. It checks the input and writes its private app home
before acknowledging startup. Check for `KVM_DEVHUB_HOME_PASS`.
The controller waits for a call on an isolated loopback forward, inspects
the leased code, threads, stacks and expression results, then edits the
function while the program is blocked. Its next call must return the new
value. A probe must count exactly one more call before removal. Look for
`KVM_DEVHUB_INSPECT_PASS`, `KVM_DEVHUB_PATCH_PASS` and `KVM_DEVHUB_PROBE_PASS`.
The test cleans up its own monitor and temporary identity. It requires no
deployed credentials or Linux guest image.

Run the same executable with `--panel` to check a client-only boot. The
controller puts `devhub` on the temporary desktop's autostart list and
forwards just its own control port through the guest gateway. The test
checks the caller's signed name and public key. It answers history,
snapshot, land status and inbox requests over the production transport.
A second snapshot on that connection confirms that the panel processed
the first round. Check for `KVM_DEVHUB_PANEL_PASS`. This functional test
does not measure rendering or use a deployed master.

## Qualifying native and Linux work together

From a clean checkout, give an x86-64 DevHub job the same build targets as
above, nested KVM with SVM or VMX, 18 GiB of RAM and a single approved
local x86-64 Linux kernel as an input. Run the following inside that job.

```sh
bash os/tools/kvm_devhub/test_linux.sh "$LINUX/vmlinux"
```

The [kernel requirements](../tools/vm_img/README.md) include built-in
virtio-fs, virtio-vsock, block, OverlayFS, tmpfs extended attributes,
devpts and SMP. The script builds a private root from the static PID 1 and
a [Rust test program](../tools/kvm_devhub/guest/probe.rs). No distribution,
registry or Linux toolchain is installed in that root. Keep the kernel and
all generated volumes outside Git.

The controller boots a four-CPU MakepadOS image with 16 GiB of memory,
holds a live native test lease beside the VM pool, and opens two guests
from a frozen template. Both guests must see multiple CPUs, receive
control messages, return the exit status of a signalled PTY and run the
test program. A two-part compressed archive
supplies a fixture and a separate writable home. A later command must
see those changes from a nested directory created by the first command.
The program also binds and reuses a Unix socket, renames a directory
with a symlink and sets a subsecond file modification time under
`/lease/tmp`. Look for `GUEST_SCRATCH_PASS` and `GUEST_INPUTS_AND_CWD_PASS`
in both leases.
The only active link or route
owner can be loopback. A kernel with IPv6 tunnelling can also register
the inactive virtual device `sit0`. The test checks private
source updates, writes to the same target path in each VM and writes
different receipts to each lease. While both guests remain leased, the
native domain must take another edit and return a new passing verdict.
The controller reads the kept files, temporary files and test artifacts
over the worker connection before releasing all three leases.

Look for `KVM_DEVHUB_OVERLAP_PASS` and `KVM_DEVHUB_LINUX_PASS`. A full
Cargo job also needs the [provisioned build root and offline dependencies](../tools/vm_img/README.md).
The small CPU-only fixture does not exercise a guest graphics driver.

## Shared resources and interpreted guests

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

## Qualification before rollout

Upgrade the master and workers together before shipping edited scripts.
The source ID now includes the owner execute bit for a shipped executable.
An older peer can report a source mismatch on that edit. Reconnect it with
the same revision and retry. Existing snapshots without a mode field use
the saved file's mode. Unchanged Git pins and plain file IDs stay valid.

* **Isolation.** Keep credentials, network connections and workspaces out of
  templates. Refresh time, identity and guest randomness on restore. Check
  concurrent siblings for leaks through files, RAM, logs, caches and devices,
  including after a forced stop. The interpreted ARM64 backend has separate
  [entropy requirements](../arm64_softvm_host/src/host_entropy.rs).
* **Hardware.** Verify [EL2 and VHE](hw/apple/usb-c-and-el2.md) at the boot
  handoff on Apple hardware. For x86 verify the selected SVM/NPT or VMX/EPT
  backend. Exercise SMP, private writes after clone, translation invalidation,
  crash capture and teardown. Check that shared GPU frames are revoked before
  reuse and that a failed PCI reset leaves the device quarantined.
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
