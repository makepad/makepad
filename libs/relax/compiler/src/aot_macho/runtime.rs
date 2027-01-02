//! Translate the small set of Relax runtime calls in a standalone process.
#![forbid(unsafe_code)]

use super::{icf::Code, Fixup, Linker, Target};
use relax_backend::{asm, rir::RelocKind};

impl Linker {
    pub(super) fn external(&mut self, name: &str) -> Result<Target, String> {
        match name {
            "args" => Ok(Target::Runtime("args")),
            "relax_alloc" => Ok(Target::Runtime("alloc")),
            "relax_alloc_zeroed" => Ok(Target::Runtime("zeroed")),
            "relax_dealloc" => Ok(Target::Import(self.import("free"))),
            "relax_realloc" => Ok(Target::Runtime("realloc")),
            "memset" | "memcpy" | "memmove" | "memcmp" | "bcmp" | "strlen" | "write" |
            "read" | "open" | "close" | "fstat" | "lseek" | "__error" | "abort" | "exit" |
            "malloc" | "calloc" | "realloc" | "free" | "posix_memalign" |
            "_NSGetArgc" | "_NSGetArgv" | "stat" | "strerror_r" | "fcntl" | "writev" |
            "_NSGetExecutablePath" | "realpath" | "readlink" | "link" | "symlink" |
            "unlink" | "rename" | "getpid" | "clock_gettime" | "mkdir" |
            "linkat" | "pipe" | "lstat" | "getcwd" | "chdir" | "atexit" |
            "pthread_self" | "__ulock_wait" | "__ulock_wake" | "dlsym" |
            "_NSGetEnviron" | "getenv" | "setenv" | "unsetenv" |
            "dup2" | "setpgid" | "getuid" | "setuid" | "setgid" | "setgroups" |
            "signal" | "sigemptyset" | "sigaddset" | "execvp" | "fork" | "_exit" |
            "waitpid" | "kill" | "poll" | "posix_spawnp" | "posix_spawn_file_actions_init" |
            "posix_spawn_file_actions_destroy" | "posix_spawn_file_actions_adddup2" |
            "posix_spawn_file_actions_addchdir_np" | "posix_spawnattr_init" |
            "posix_spawnattr_destroy" | "posix_spawnattr_setflags" |
            "posix_spawnattr_setpgroup" | "posix_spawnattr_setsigdefault" => Ok(Target::Import(self.import(name))),
            _ => Err(format!("unbound external {name}")),
        }
    }

    pub(super) fn runtime(&mut self, name: &'static str) -> Result<Code, String> {
        // Darwin's malloc provides 16-byte alignment. Preserve larger alignments
        // through reallocation, and keep the original block on failure.
        let source = match name {
            "args" => "
                stp x29, x30, [sp, #-32]!
                mov x29, sp
                bl _NSGetArgv
                ldr x1, [x0]
                str x1, [sp, #16]
                bl _NSGetArgc
                ldr w0, [x0]
                ldr x1, [sp, #16]
                ldp x29, x30, [sp], #32
                ret",
            "alloc" => "
                cmp x1, #16
                b.hi aligned
                b malloc
            aligned:
                stp x29, x30, [sp, #-32]!
                mov x29, sp
                mov x2, x0
                add x0, sp, #16
                bl posix_memalign
                cmp w0, #0
                ldr x0, [sp, #16]
                csel x0, x0, xzr, eq
                ldp x29, x30, [sp], #32
                ret",
            "zeroed" => "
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
                ret",
            "realloc" => "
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
                ret",
            _ => return Err(format!("unknown runtime shim {name}")),
        };
        let block = asm::assemble(asm::TargetArch::Arm64, asm::Format::MachO, asm::Kind::Global,
            &[asm::Piece::Text(source.into())], &[], false).map_err(|why| format!("{name}: {why:?}"))?;
        let mut fixes = Vec::new();
        for fix in block.fixups {
            let (asm::FixKind::A64Branch26, asm::Value::Sym(asm::SymRef::Name(symbol), addend)) = (fix.kind, fix.target) else {
                return Err(format!("unexpected fixup in {name}"));
            };
            let target = self.external(&symbol)?;
            fixes.push(Fixup { at: fix.at as usize, kind: RelocKind::A64Branch26, target, addend });
        }
        Ok(Code { target: Target::Runtime(name), bytes: block.sections.into_iter().next().unwrap().bytes, align: 4, fixes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shims_use_direct_calls_and_only_declared_imports() {
        let mut linker = Linker::default();
        let mut code = Vec::new();
        for name in ["args", "alloc", "zeroed", "realloc"] {
            let shim = linker.runtime(name).unwrap();
            assert_eq!(shim.target, Target::Runtime(name));
            assert!(!shim.bytes.is_empty());
            code.push(shim);
        }
        let lengths: Vec<_> = code.iter().map(|b| (b.target, b.bytes.len())).collect();
        linker.place_code(code, &Default::default(), true, false);
        let mut at = 0;
        for (target, len) in lengths {
            assert_eq!(linker.locations[&target], super::super::Location::Text(at));
            at += len;
        }
        assert_eq!(linker.text.len(), at);
        assert_eq!(linker.imports, ["__NSGetArgv", "__NSGetArgc", "_malloc", "_posix_memalign",
            "_calloc", "_memset", "_realloc", "_memcpy", "_free"]);
        assert_eq!(linker.fixes.len(), 11);
        for f in linker.fixes {
            assert_eq!(f.kind, RelocKind::A64Branch26);
            assert_eq!(f.addend, 0);
            assert!(matches!(f.target, Target::Import(_) | Target::Runtime("alloc")));
            assert_eq!(linker.text[f.at + 3] & 0x7c, 0x14);
        }
    }
}
