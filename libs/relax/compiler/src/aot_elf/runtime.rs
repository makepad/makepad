//! Process start and the small set of Relax runtime calls in a standalone program.
use super::{Fixup, Linker, Location, Target};
use super::image::{ElfArch, Import};
use relax_backend::{asm::{self, FixKind}, rir::RelocKind};

impl Linker {
    pub(super) fn external(&mut self, name: &str) -> Result<Target, String> {
        match name {
            "args" => Ok(Target::Runtime("args")),
            "relax_alloc" => Ok(Target::Runtime("alloc")),
            "relax_alloc_zeroed" => Ok(Target::Runtime("zeroed")),
            "relax_dealloc" => Ok(self.import("free", false)),
            "relax_realloc" => Ok(Target::Runtime("realloc")),
            // glibc links atexit statically into each program.
            "atexit" => Ok(Target::Runtime("atexit")),
            "environ" => Ok(self.import(name, true)),
            "memset" | "memcpy" | "memmove" | "memcmp" | "bcmp" | "strlen" | "write" |
            "read" | "open" | "close" | "fstat" | "lseek" | "__errno_location" | "abort" | "exit" |
            "malloc" | "calloc" | "realloc" | "free" | "aligned_alloc" |
            "__libc_start_main" | "__cxa_atexit" | "stat" | "__xpg_strerror_r" | "fcntl" | "writev" |
            "realpath" | "readlink" | "link" | "symlink" |
            "unlink" | "rename" | "getpid" | "gettid" | "clock_gettime" | "mkdir" |
            "linkat" | "pipe" | "pipe2" | "lstat" | "getcwd" | "chdir" |
            "pthread_self" | "syscall" | "getrandom" | "getenv" | "setenv" | "unsetenv" |
            "dup2" | "setpgid" | "getuid" | "setuid" | "setgid" | "setgroups" |
            "signal" | "sigemptyset" | "sigaddset" | "execvp" | "fork" | "_exit" |
            "waitpid" | "kill" | "poll" | "posix_spawnp" | "posix_spawn_file_actions_init" |
            "posix_spawn_file_actions_destroy" | "posix_spawn_file_actions_adddup2" |
            "posix_spawn_file_actions_addchdir_np" | "posix_spawnattr_init" |
            "posix_spawnattr_destroy" | "posix_spawnattr_setflags" |
            "posix_spawnattr_setpgroup" | "posix_spawnattr_setsigdefault" => Ok(self.import(name, false)),
            _ => Err(format!("unbound external {name}")),
        }
    }

    fn import(&mut self, name: &str, object: bool) -> Target {
        if let Some(i) = self.imports.iter().position(|i| i.name == name) { return Target::Import(i); }
        // glibc binds a reference without a version to a function's first version. On x86-64
        // these changed: realpath did not accept a null buffer, and posix_spawnp ran a file
        // without a format as a shell script. AArch64 glibc started after both.
        let version = match (self.arch, name) {
            (ElfArch::X86_64, "realpath") => Some("GLIBC_2.3"),
            (ElfArch::X86_64, "posix_spawnp") => Some("GLIBC_2.15"),
            _ => None,
        };
        self.imports.push(Import { name: name.into(), object, version });
        Target::Import(self.imports.len() - 1)
    }

    pub(super) fn runtime(&mut self, name: &'static str) -> Result<Location, String> {
        // The stack pointer at entry. It points at argc, then argv.
        if name == "stack" { return Ok(self.zeroed(8, 8)); }
        let keep_stack = self.locations.contains_key(&Target::Runtime("stack"));
        let source = shim(self.arch, name, keep_stack).ok_or_else(|| format!("unknown runtime shim {name}"))?;
        let (arch, align) = match self.arch {
            ElfArch::X86_64 => (asm::TargetArch::X64, 1),
            ElfArch::Aarch64 => (asm::TargetArch::Arm64, 4),
        };
        let block = asm::assemble(arch, asm::Format::Elf, asm::Kind::Global, &[asm::Piece::Text(source)], &[], false)
            .map_err(|why| format!("{name}: {why:?}"))?;
        let mut fixes = Vec::with_capacity(block.fixups.len());
        for fix in block.fixups {
            let asm::Value::Sym(asm::SymRef::Name(symbol), 0) = fix.target else {
                return Err(format!("unexpected fixup in {name}"));
            };
            let kind = match fix.kind {
                FixKind::X64Branch32 => RelocKind::X64Branch32,
                FixKind::X64Rel32 { tail: 0 } => RelocKind::X64Rel32,
                FixKind::A64Branch26 => RelocKind::A64Branch26,
                FixKind::A64Page21 => RelocKind::A64Adrp,
                FixKind::A64Lo12 { scale: 0 } => RelocKind::A64AddLo12,
                FixKind::A64Lo12 { scale: 3 } => RelocKind::A64LdrLo12X,
                other => return Err(format!("unexpected fixup {other:?} in {name}")),
            };
            let target = match symbol.as_str() {
                "program_main" => Target::Function(self.main),
                "program_stack" => Target::Runtime("stack"),
                "program_start_main" => Target::Runtime("main"),
                name => self.external(name)?,
            };
            fixes.push(Fixup { at: fix.at as usize, kind, target, addend: 0 });
        }
        let bytes = block.sections.into_iter().next().unwrap().bytes;
        Ok(self.body(Target::Runtime(name), bytes, align, fixes))
    }
}

/// `start` is the process entry point. __libc_start_main(main, argc, argv, init, fini,
/// rtld_fini, stack_end) registers the loader's finalizer and passes main's result to exit;
/// libc itself is initialized by then, with environ set. malloc aligns to 16 bytes on both
/// architectures. Larger alignments survive reallocation, and a failure keeps the old block.
fn shim(arch: ElfArch, name: &str, keep_stack: bool) -> Option<String> {
    use ElfArch::*;
    Some(match (arch, name) {
        (X86_64, "start") => format!("
                xor ebp, ebp
                {}
                mov r9, rdx
                pop rsi
                mov rdx, rsp
                and rsp, -16
                push rax
                push rsp
                xor r8d, r8d
                xor ecx, ecx
                lea rdi, [rip + program_start_main]
                call __libc_start_main
                ud2", if keep_stack { "mov qword ptr [rip + program_stack], rsp" } else { "" }),
        (Aarch64, "start") => format!("
                mov x29, #0
                mov x30, #0
                mov x5, x0
                ldr x1, [sp]
                add x2, sp, #8
                mov x6, sp
                {}
                adrp x0, program_start_main
                add x0, x0, :lo12:program_start_main
                mov x3, #0
                mov x4, #0
                bl __libc_start_main
                brk #1", if keep_stack { "adrp x3, program_stack\nstr x6, [x3, :lo12:program_stack]" } else { "" }),
        (X86_64, "main") => "
                push rax
                call program_main
                xor eax, eax
                pop rcx
                ret".into(),
        (Aarch64, "main") => "
                stp x29, x30, [sp, #-16]!
                mov x29, sp
                bl program_main
                mov w0, #0
                ldp x29, x30, [sp], #16
                ret".into(),
        // The count and the vector, in the two integer result registers.
        (X86_64, "args") => "
                mov rdx, qword ptr [rip + program_stack]
                mov rax, qword ptr [rdx]
                add rdx, 8
                ret".into(),
        (Aarch64, "args") => "
                adrp x1, program_stack
                ldr x1, [x1, :lo12:program_stack]
                ldr x0, [x1], #8
                ret".into(),
        (X86_64, "atexit") => "
                xor esi, esi
                xor edx, edx
                jmp __cxa_atexit".into(),
        (Aarch64, "atexit") => "
                mov x1, #0
                mov x2, #0
                b __cxa_atexit".into(),
        (X86_64, "alloc") => "
                cmp rsi, 16
                jbe malloc
                xchg rdi, rsi
                jmp aligned_alloc".into(),
        (Aarch64, "alloc") => "
                cmp x1, #16
                b.hi aligned
                b malloc
            aligned:
                mov x2, x0
                mov x0, x1
                mov x1, x2
                b aligned_alloc".into(),
        (X86_64, "zeroed") => "
                cmp rsi, 16
                ja aligned
                mov esi, 1
                jmp calloc
            aligned:
                push rdi
                call relax_alloc
                pop rdx
                test rax, rax
                je done
                mov rdi, rax
                xor esi, esi
                jmp memset
            done:
                ret".into(),
        (Aarch64, "zeroed") => "
                cmp x1, #16
                b.hi aligned
                mov x1, #1
                b calloc
            aligned:
                stp x29, x30, [sp, #-32]!
                mov x29, sp
                str x0, [sp, #16]
                bl relax_alloc
                cbz x0, done
                mov w1, #0
                ldr x2, [sp, #16]
                bl memset
            done:
                ldp x29, x30, [sp], #32
                ret".into(),
        (X86_64, "realloc") => "
                cmp rdx, 16
                ja aligned
                mov rsi, rcx
                jmp realloc
            aligned:
                push rbx
                push r12
                push rax
                mov rbx, rdi
                cmp rsi, rcx
                cmova rsi, rcx
                mov r12, rsi
                mov rdi, rcx
                mov rsi, rdx
                call relax_alloc
                test rax, rax
                je done
                mov rdi, rax
                mov rsi, rbx
                mov rdx, r12
                mov r12, rax
                call memcpy
                mov rdi, rbx
                call free
                mov rax, r12
            done:
                pop rcx
                pop r12
                pop rbx
                ret".into(),
        (Aarch64, "realloc") => "
                cmp x2, #16
                b.hi aligned
                mov x1, x3
                b realloc
            aligned:
                stp x29, x30, [sp, #-48]!
                mov x29, sp
                cmp x1, x3
                csel x1, x1, x3, lo
                stp x0, x1, [sp, #16]
                mov x0, x3
                mov x1, x2
                bl relax_alloc
                cbz x0, done
                str x0, [sp, #32]
                ldp x1, x2, [sp, #16]
                bl memcpy
                ldr x0, [sp, #16]
                bl free
                ldr x0, [sp, #32]
            done:
                ldp x29, x30, [sp], #48
                ret".into(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shims_call_and_address_only_what_they_declare() {
        for arch in [ElfArch::X86_64, ElfArch::Aarch64] {
            let mut linker = Linker::new(arch, 7);
            for name in ["args", "atexit", "alloc", "zeroed", "realloc", "main"] {
                let at = linker.code.len();
                assert!(matches!(linker.runtime(name).unwrap(), Location::Code(n) if n == at));
                assert!(!linker.code[at].bytes.is_empty());
            }
            let fixes = |l: &Linker, from: usize| l.code[from..].iter().flat_map(|b| &b.fixes).map(|f| (f.target, f.kind, f.addend)).collect::<Vec<_>>();
            assert!(fixes(&linker, 0).iter().any(|f| f.0 == Target::Function(7)));
            let before = linker.code.len();
            linker.runtime("start").unwrap();
            let stack = |l: &Linker, from: usize| fixes(l, from).iter().filter(|f| f.0 == Target::Runtime("stack")).count();
            assert_eq!(stack(&linker, before), 0);

            // A program that reads its arguments has the entry point keep the stack pointer.
            let slot = linker.runtime("stack").unwrap();
            assert_eq!((slot, linker.contents.bss_len), (Location::Bss(0), 8));
            linker.locations.insert(Target::Runtime("stack"), slot);
            let before = linker.code.len();
            linker.runtime("start").unwrap();
            assert!(stack(&linker, before) > 0);

            let names: Vec<_> = linker.imports.iter().map(|i| i.name.as_str()).collect();
            assert_eq!(names, ["__cxa_atexit", "malloc", "aligned_alloc", "calloc", "memset", "realloc", "memcpy", "free", "__libc_start_main"]);
            assert!(linker.imports.iter().all(|i| !i.object && i.version.is_none()));
            for (target, kind, addend) in fixes(&linker, 0) {
                assert_eq!(addend, 0);
                let import = matches!(target, Target::Import(_));
                assert!(!import || matches!(kind, RelocKind::X64Branch32 | RelocKind::A64Branch26));
            }
        }
    }

    #[test]
    fn only_the_versions_that_changed_are_named() {
        for (arch, realpath, spawn) in [(ElfArch::X86_64, Some("GLIBC_2.3"), Some("GLIBC_2.15")), (ElfArch::Aarch64, None, None)] {
            let mut linker = Linker::new(arch, 0);
            for name in ["realpath", "posix_spawnp", "write"] { linker.external(name).unwrap(); }
            let versions: Vec<_> = linker.imports.iter().map(|i| i.version).collect();
            assert_eq!(versions, [realpath, spawn, None]);
            assert_eq!(linker.external("write"), linker.external("write"));
            assert!(linker.external("__relax_thread_spawn").unwrap_err().contains("unbound"));
            linker.external("environ").unwrap();
            let objects: Vec<_> = linker.imports.iter().map(|i| i.object).collect();
            assert_eq!(objects, [false, false, false, true]);
        }
    }
}
