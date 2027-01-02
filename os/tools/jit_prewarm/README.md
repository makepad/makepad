# MakepadOS JIT install

`jit-prewarm` lets a build machine prepare an initial MakepadOS boot. From
the resident JIT itself and the trusted source packs, it builds each app and
writes one `MKPPOOL3` archive of the code and one bundle of the CodeDBs. A
device keeps them under `/cache/release/` and `/cache/codedb/`. The resident
JIT checks the archive's root and the app's seal against its own sources,
compiler and host ABI before any of the code runs, and boots cold on a refusal.

Use the trusted, clean checkout and build configuration that produced the Git
packs and resident JIT. The tool reads the pack identities from their headers.
Host build scripts and proc macros may run. Target code never runs in the
producer. Keep the producer cache private and sign the resulting installation
in the normal packaging step.

Build the standalone tool with
`cargo build --offline --release --manifest-path os/tools/jit_prewarm/Cargo.toml`.
Run it from the workspace root with the bundled Relax standard library available.

```sh
jit-prewarm --jit-elf makepad-jit --app wm --target x86_64-linux \
    --git-pack git.pack --std-bundle std.bundle \
    --cache-dir target/jit-prewarm --out pool.v3 --out-codedb codedb.bundle
```

The archive is the file the device maps: an install copies it and never
rewrites it. Its root, which the tool prints, covers every byte. A signed
release carries the archive under its signature. The device then holds that
root and refuses any other byte. What a device compiles itself goes to its own
pool under `/cache/code/`. A WM archive also holds the child apps whose sources
the packs carry. Each app's CodeDB goes in the bundle, so the resident hydrates
its front on demand without rebuilding it. An install selects the archive only
once all of it checked out, and keeps the one it replaces for a rollback.

`--strict` refuses unportable slots and any app without a pool build. Without
it, a child app that cannot be published boots cold on the device. The primary
app must always publish. Supported tags are `aarch64-linux-llsc`,
`aarch64-linux-lse` and `x86_64-linux`. Select the CPU mode the resident JIT
reports. In particular, an ARM64 CPU with LSE hardware may still use the LL/SC
target if the system does not advertise LSE to the JIT.

## Reuse and limits

Keep `--cache-dir` across invocations. Each CPU mode has its own producer
stores. Machine code reuse depends on the lowered body, positions, ABI, options
and compiler identity.

The installer mounts its packs at `/src` and its standard library at `/std`,
so identities match MakepadOS even when a build host keeps the sources in
different folders. Direct calls and function addresses use stable callee
identities. The receiver binds references to data, statics, symbols and thread
locals using its own addresses and checks the target's TLS layout. Unsupported
relocations, mismatched placement and dependencies the producer cannot certify
require resident compilation.
