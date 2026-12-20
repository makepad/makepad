# Isolating selected workloads on MakepadOS

This is a proposed boundary for the browser, Linux binaries and
[Devhub workers](devhub-workers.md). Today a trusted Makepad app, its JIT
and the kernel share an address space. A Relax domain provides app lifetime,
statics and resource accounting. A native memory fault in one can still
corrupt the others. All code with direct access to the host address space,
including its dependencies and generated code, belongs to the trusted base.

## Keep the trusted path simple

Keep the existing host scheduler, direct calls and shared buffers for trusted
apps. Schedule a virtual CPU like a worker only when a client needs isolation.
One guest can run a group of mutually trusting processes. A job, renderer or
Linux process tree that needs its own security boundary gets a fresh guest.
A hardware-required request must fail closed on a machine without a usable
hardware backend.

| Workload | What runs inside the boundary | What the host retains |
| --- | --- | --- |
| Built-in desktop and trusted apps | No guest required | Direct window, compute and storage services |
| Web content | Minimal MakepadOS runtime, page engine and script execution | Browser chrome, navigation authority, permission checks, network and GPU |
| Native Devhub job | Minimal MakepadOS, Relax and the untrusted build, including build scripts and macros | Scheduler, source identity, credentials, acceptance of outputs |
| Linux app or build | A hardware VM with a Linux kernel and a compatible userspace | Window or job contract, explicitly granted resources |
| Optional Linux ABI experiment | Guest MakepadOS kernel providing Linux calls to user processes | Same job contract as the native guest |

The first two guest types need no Linux code to execute a Makepad program.
Moving the worker OS and moving the tools inside a job are independent decisions.

## What EL2 would do

The [Apple boot path](hw/apple/usb-c-and-el2.md) currently returns to EL1 on
primary and secondary CPUs. Its standalone hypervisor tracer is a different
payload. The ARM64 PAL in [pal_arm64.rs](../kernel/src/arch/arm64/pal_arm64.rs)
has no working hardware VM creation, mapping or execution service.
[Terminal](terminal-linux.md) can boot Linux today through an interpreter.
The x86 hardware path has a separate register and exit model in
[the VM ABI](../abi/src/hv.rs).

On a live M4 boot, CurrentEL read as EL1. PFR0.EL2 and MMFR1.VH both read
as 1. MMFR0.TGran4_2 and TGran16_2 both read as 2, and MMFR1.VMIDBits as
0. These indicate VHE, 4 and 16 KiB stage-2 granules and 8-bit VMIDs.
See Arm's [MMFR0](https://support.arm.com/documentation/109416/0100/AArch64-registers/AArch64-Identification-Registers-summary/ID-AA64MMFR0-EL1--AArch64-Memory-Model-Feature-Register-0)
and [MMFR1](https://support.arm.com/documentation/111107/2026-09/AArch64-Registers/ID-AA64MMFR1-EL1--AArch64-Memory-Model-Feature-Register-1)
field definitions. This is a capability observation. Boot-time control of
each participating core and successful guest entry still need proving.

A small resident EL2 monitor could install its own vectors, stacks and
translation state before the return to EL1, including on secondary CPUs.
Read back HCR and handle the actual E2H register layout. Keep the trusted
host at EL1. A vCPU worker would enter through HVC, with guest code at
EL1 or EL0 under [stage-2 translation](https://documentation-service.arm.com/static/63739bde5854836459183244).
Only world switches and selected traps need EL2. Ordinary guest calls can
stay inside the guest. The design trusts the host and makes no promise of
protecting a guest from arbitrary host writes.

* Give each guest a private stage-2 root. Map owned pages only, plus explicit
  read-only or message regions. Leave host memory, MMIO, interrupt controllers
  and monitor pages unmapped. Validate sub-page ownership when the host and
  guest page sizes differ. Stop all users, invalidate translations on every
  participating core and complete the architectural barriers before reusing
  a page or VMID. A VMID is a reusable hardware tag, never a client identity.
* Save and restore CPU, floating-point, timer, interrupt and system state.
  Trap or disable unsupported features and account for Apple-specific state.
  Enforce preemption outside guest control. Prove a non-yielding guest cannot
  starve input, display or the scheduler before allowing arbitrary workloads.
* Use a common create, map, run, cancel and destroy contract with per-ISA
  register types and typed exits. Keep devices on the host. A CPU translation
  boundary alone cannot constrain device DMA. Begin with copied buffers,
  validate lengths and ownership, and revoke outstanding requests on exit.
  Reuse no writable page while a device or another vCPU still owns it.
* Before enabling untrusted work, test two guests mapping the same guest
  address to different pages, permission faults, forced exits, VMID rollover,
  cross-core migration, stale tokens, resource exhaustion and cancellation
  during I/O. Verify the host and sibling guest continue making progress.

## Browser boundary

[SiteTransport](../../libs/web/runtime/src/site_host.rs) already provides
commands, events, backpressure and termination. The
[serializing implementation](../../libs/web/runtime/src/site_wire.rs)
still wraps a thread. Its codec is a starting point for crossing a VM
boundary. Replace service handles, function pointers and shared Rust objects
with explicitly granted operations. Keep synchronous queries off the UI
thread. Validate sizes before allocation and keep the last good frame while
a request is outstanding.

Assign each renderer an opaque identity and navigation generation. Derive
its authority from the host's committed origin and storage partition.
Isolate opaque origins and cross-origin frames as required. Revoke old
permissions and reject late messages on navigation. Start with copied
pixel rectangles clipped to an assigned surface. A display list, shader or
GPU handle sent by a renderer is untrusted input. Never pass it directly
to the driver. Test renderer death and blocked queues while another tab
remains interactive.

## Start with a Linux guest for Chrome

Run the browser and its process tree together in a hardware VM per trust
boundary, such as a browser profile. Keep Chromium's
[Linux sandbox](https://chromium.googlesource.com/chromium/src/+/main/sandbox/linux/README.md)
enabled inside the guest, including namespace and seccomp support. Its
own renderer isolation still matters for cookies and other tabs. The host
owns the outer window, input, and permission prompts. Begin with a copied
pixel buffer and explicit file transfers. No host filesystem, credentials,
clipboard or device access by default.

The guest kernel adds memory, boot and patching costs. It also keeps Linux
syscall compatibility, the dynamic loader, process management and Linux
policy inside the guest. The host must still defend the VM monitor,
device backends and every broker message against a compromised guest.
Reusing a clean, pre-login guest template could reduce launch time. Supply
fresh entropy and identity after cloning and keep each writable profile
private. Benchmark cold boot and resume separately.

For small, fixed command sets, consider a guest ABI implementation if it
measurably reduces memory or startup time. A syscall translator by itself
does not contain native memory faults. An ABI inside the same VM boundary
can have the same protection from the host's perspective. Choose between
the two based on measured costs and coverage.

## Linux without a Linux kernel

[Ferrite](https://github.com/lxe/ferrite#ferrite) reports substantial
x86-64 Linux userspace coverage, including Chromium and Rust builds. Its
[hardware safety notes](https://github.com/lxe/ferrite#status-and-hardware-safety)
warn against untrusted workloads. ABI compatibility and isolation require
separate evidence. An ARM64 host also needs compatible ARM64 user binaries
or an explicit translation engine for another ISA.

For a first compatibility test, run a small static AArch64 ELF under SoftVM.
The [SVC instruction](../arm64_softvm/src/cpu/exec_int.rs) already produces
exception class 0x15. With no vector installed the emulator can return
a trap to a harness. Compare writes, exits, invalid pointers and unsupported
calls to a real Linux guest. Keep the loader, virtual address checks, file
descriptors and process state inside the container. A native implementation
needs guest EL0 mappings and an EL1 syscall handler. Let the host see only
bounded broker messages. Never expose a host pointer, PAL table, or direct
host syscall dispatcher to the binary.

Require a workload-specific suite before claiming support for dynamic
linking, TLS, signals, threads, futexes, process creation, files, networking
or graphics. Keep full-kernel jobs available until their actual toolchains
pass. Include the terminal protocol in the trust boundary. In particular,
an isolated console must not be able to set the host clipboard via OSC 52
without an explicit grant.
