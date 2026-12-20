//! The verifier's hardware sandbox: candidate code runs in-process, but fenced.
//!
//! - [`ExecMem`]: executable memory for one code object, written (and its symbol fixups
//!   patched at its final address) before it can run, W^X; unmapped on drop.
//! - [`GuardedBuf`]: an input or output buffer between two `PROT_NONE` pages, its bytes against
//!   the leading or the trailing guard, read-only unless the fn may write it: a one-byte
//!   under-read, over-read or stray write faults at once.
//! - The call trampoline (assembled by Relax's own assembler at first use): saves the host's
//!   callee-saved registers, fills them with distinct 64-bit poison values, loads the
//!   arguments, calls the code, records the results and what the callee-saved registers and
//!   the stack pointer hold on return, and restores the host's registers. A fault inside it
//!   lands on its recovery path (the fault handler moves the pc there), so a faulting candidate
//!   is a [`Fault`] value, not a dead process.
//! - The fault catcher ([`Session`]): handlers for SIGSEGV / SIGBUS / SIGILL / SIGFPE while a
//!   session lives, armed only around a run on the session's thread (every fault there while
//!   armed is the run's: the candidate's, or the baseline's, which makes the case invalid);
//!   every other fault goes to the handler it replaced (Relax's own, std's), and the replaced
//!   handlers come back when the session ends. Sessions are serial (one context, one lock).
//!
//! A per-session watchdog targets only this pthread with SIGURG (normally ignored).
//! An expired generation can redirect execution only between saving and restoring
//! the trampoline frame. The same guard covers timed batches and baseline calls.
//!
//! Unix (macOS, Linux, Android) on aarch64 and x86_64; elsewhere a session is refused.

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
pub(crate) use imp::*;

/// A fault a run took.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Fault {
    pub sig: i32,
    pub pc: u64,
    pub addr: u64,
}

/// What a run left.
#[derive(Clone, Debug)]
pub(crate) struct RunOut {
    pub ret_i: [u64; 2],
    pub ret_f: [u64; 2],
    pub fault: Option<Fault>,
    /// (register, expected, actual): the first callee-saved register (or the stack pointer)
    /// that did not hold its value
    pub clobber: Option<(String, u64, u64)>,
}

/// The poison a callee-saved register holds while the candidate runs (distinct per register,
/// never a plausible pointer or small integer).
pub(crate) fn canary(i: usize) -> u64 {
    0xC0DE_5AFE_0000_0000 ^ ((i as u64 + 1).wrapping_mul(0x0101_0001_0F1D_2B3D))
}

/// The bytes of a text that assembles to one code section with no fixups (the trampolines).
pub(crate) fn assemble_plain(text: &str) -> Result<Vec<u8>, String> {
    use relax_backend::asm;
    let out = asm::assemble(asm::Arch::host(), asm::Format::host(), asm::Kind::Global, &[asm::Piece::Text(text.to_string())], &[], false).map_err(|e| e.to_string())?;
    if !out.fixups.is_empty() {
        return Err("trampoline has fixups".to_string());
    }
    Ok(out.sections.into_iter().filter(|s| s.exec).flat_map(|s| s.bytes).collect())
}

#[cfg(not(all(unix, any(target_arch = "aarch64", target_arch = "x86_64"))))]
mod imp_none {
    pub(crate) fn unsupported() -> String {
        "superopt verification runs on unix aarch64 / x86_64 hosts only".to_string()
    }
}
#[cfg(not(all(unix, any(target_arch = "aarch64", target_arch = "x86_64"))))]
pub(crate) use imp_none::*;

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod imp {
    use super::{canary, Fault, RunOut};
    use std::cell::UnsafeCell;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};

    const PROT_NONE: i32 = 0;
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const PROT_EXEC: i32 = 4;
    const MAP_PRIVATE: i32 = 0x02;
    #[cfg(target_vendor = "apple")]
    const MAP_ANON: i32 = 0x1000;
    #[cfg(target_vendor = "apple")]
    const MAP_JIT: i32 = 0x800;
    #[cfg(not(target_vendor = "apple"))]
    const MAP_ANON: i32 = 0x20;

    extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
        fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
        fn pthread_self() -> usize;
        fn pthread_kill(t: usize, sig: i32) -> i32;
        fn pthread_sigmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
        #[cfg(target_vendor = "apple")]
        fn pthread_jit_write_protect_np(enabled: i32);
        #[cfg(target_vendor = "apple")]
        fn sys_icache_invalidate(start: *mut u8, len: usize);
    }

    fn page() -> usize {
        crate::os::mem::page_size() as usize
    }

    fn round_up(n: usize, p: usize) -> usize {
        n.div_ceil(p) * p
    }

    // ------------------------------------------------------------------ executable memory

    /// One code object's executable pages.
    pub(crate) struct ExecMem {
        base: *mut u8,
        map_len: usize,
        len: usize,
    }

    unsafe impl Send for ExecMem {}
    unsafe impl Sync for ExecMem {}

    impl ExecMem {
        /// Maps `code`, lets `patch` fill its address-dependent fields at the final address,
        /// then makes it executable (and never writable again).
        pub(crate) fn new(code: &[u8], patch: impl FnOnce(&mut [u8], u64) -> Result<(), String>) -> Result<ExecMem, String> {
            let map_len = round_up(code.len().max(1), page());
            unsafe {
                #[cfg(target_vendor = "apple")]
                let base = mmap(std::ptr::null_mut(), map_len, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANON | MAP_JIT, -1, 0);
                #[cfg(not(target_vendor = "apple"))]
                let base = mmap(std::ptr::null_mut(), map_len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
                if base as isize == -1 || base.is_null() {
                    return Err("mmap of code memory failed".to_string());
                }
                let m = ExecMem { base, map_len, len: code.len() };
                #[cfg(target_vendor = "apple")]
                pthread_jit_write_protect_np(0);
                let buf = std::slice::from_raw_parts_mut(base, code.len());
                buf.copy_from_slice(code);
                let r = patch(buf, base as u64);
                #[cfg(target_vendor = "apple")]
                {
                    pthread_jit_write_protect_np(1);
                    sys_icache_invalidate(base, map_len);
                }
                r?;
                #[cfg(not(target_vendor = "apple"))]
                {
                    if mprotect(base, map_len, PROT_READ | PROT_EXEC) != 0 {
                        return Err("mprotect of code memory failed".to_string());
                    }
                    crate::os::mem::flush_code(base as u64, map_len);
                }
                Ok(m)
            }
        }

        pub(crate) fn addr(&self) -> u64 {
            self.base as u64
        }

        pub(crate) fn contains(&self, pc: u64) -> bool {
            pc >= self.addr() && pc < self.addr() + self.len as u64
        }
    }

    impl Drop for ExecMem {
        fn drop(&mut self) {
            unsafe {
                munmap(self.base, self.map_len);
            }
        }
    }

    // ------------------------------------------------------------------ guarded buffers

    /// A buffer between two inaccessible pages.
    pub(crate) struct GuardedBuf {
        base: *mut u8,
        map_len: usize,
        data: *mut u8,
        len: usize,
    }

    impl GuardedBuf {
        /// `bytes` against the trailing guard (`right`) or the leading one; read-only unless
        /// `writable`.
        pub(crate) fn new(bytes: &[u8], right: bool, writable: bool, offset: usize) -> Result<GuardedBuf, String> {
            let p = page();
            let payload = round_up(bytes.len() + offset, p);
            let map_len = payload + 2 * p;
            unsafe {
                let base = mmap(std::ptr::null_mut(), map_len, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0);
                if base as isize == -1 || base.is_null() {
                    return Err("mmap of a guarded buffer failed".to_string());
                }
                let data = if right { base.add(p + payload - bytes.len()) } else { base.add(p + offset) };
                let g = GuardedBuf { base, map_len, data, len: bytes.len() };
                if payload > 0 {
                    if mprotect(base.add(p), payload, PROT_READ | PROT_WRITE) != 0 {
                        return Err("mprotect of a guarded buffer failed".to_string());
                    }
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
                    if !writable && mprotect(base.add(p), payload, PROT_READ) != 0 {
                        return Err("mprotect of a guarded buffer failed".to_string());
                    }
                }
                Ok(g)
            }
        }

        pub(crate) fn ptr(&self) -> u64 {
            self.data as u64
        }

        pub(crate) fn bytes(&self) -> Vec<u8> {
            unsafe { std::slice::from_raw_parts(self.data, self.len).to_vec() }
        }

    }

    impl Drop for GuardedBuf {
        fn drop(&mut self) {
            unsafe {
                munmap(self.base, self.map_len);
            }
        }
    }

    // ------------------------------------------------------------------ the context

    /// What the trampolines read and write; its address is baked into them.
    #[repr(C)]
    struct Ctx {
        fn_ptr: u64,         // 0
        iargs: [u64; 8],     // 8
        fargs: [u64; 8],     // 72
        canary_x: [u64; 10], // 136
        canary_d: [u64; 8],  // 216
        host_x: [u64; 12],   // 280
        host_d: [u64; 8],    // 376
        host_sp: u64,        // 440
        obs_x: [u64; 10],    // 448
        obs_d: [u64; 8],     // 528
        obs_sp: u64,         // 592
        obs_fp: u64,         // 600
        ret_i: [u64; 2],     // 608
        ret_f: [u64; 2],     // 624
        faulted: u64,        // 640
        fault_sig: u64,      // 648
        fault_pc: u64,       // 656
        fault_addr: u64,     // 664
        iters: u64,          // 672
        bench_fn: u64,       // 680
        active: u64,         // 688
    }

    const O_FN: usize = 0;
    const O_IARGS: usize = 8;
    const O_FARGS: usize = 72;
    const O_CAN_X: usize = 136;
    #[cfg(target_arch = "aarch64")]
    const O_CAN_D: usize = 216;
    const O_HOST_X: usize = 280;
    #[cfg(target_arch = "aarch64")]
    const O_HOST_D: usize = 376;
    const O_HOST_SP: usize = 440;
    const O_OBS_X: usize = 448;
    #[cfg(target_arch = "aarch64")]
    const O_OBS_D: usize = 528;
    const O_OBS_SP: usize = 592;
    #[cfg(target_arch = "aarch64")]
    const O_OBS_FP: usize = 600;
    const O_RET_I: usize = 608;
    const O_RET_F: usize = 624;
    const O_ITERS: usize = 672;
    const O_BENCH_FN: usize = 680;
    const O_ACTIVE: usize = std::mem::offset_of!(Ctx, active);

    struct CtxCell(UnsafeCell<Ctx>);
    unsafe impl Sync for CtxCell {}

    const EMPTY_CTX: Ctx = Ctx {
        fn_ptr: 0,
        iargs: [0; 8],
        fargs: [0; 8],
        canary_x: [0; 10],
        canary_d: [0; 8],
        host_x: [0; 12],
        host_d: [0; 8],
        host_sp: 0,
        obs_x: [0; 10],
        obs_d: [0; 8],
        obs_sp: 0,
        obs_fp: 0,
        ret_i: [0; 2],
        ret_f: [0; 2],
        faulted: 0,
        fault_sig: 0,
        fault_pc: 0,
        fault_addr: 0,
        iters: 0,
        bench_fn: 0,
        active: 0,
    };
    static CTX: CtxCell = CtxCell(UnsafeCell::new(EMPTY_CTX));

    fn ctx() -> *mut Ctx {
        CTX.0.get()
    }

    /// The integer callee-saved registers the trampoline poisons, by name.
    #[cfg(target_arch = "aarch64")]
    const SAVED_X: &[&str] = &["x19", "x20", "x21", "x22", "x23", "x24", "x25", "x26", "x27", "x28"];
    #[cfg(target_arch = "x86_64")]
    const SAVED_X: &[&str] = &["rbx", "rbp", "r12", "r13", "r14", "r15"];
    /// The float callee-saved registers (their low 64 bits).
    #[cfg(target_arch = "aarch64")]
    const SAVED_D: &[&str] = &["d8", "d9", "d10", "d11", "d12", "d13", "d14", "d15"];
    #[cfg(target_arch = "x86_64")]
    const SAVED_D: &[&str] = &[];

    // ------------------------------------------------------------------ the trampolines

    #[cfg(target_arch = "aarch64")]
    fn ld_ctx(r: &str, ctx: u64) -> String {
        let mut s = format!("movz {}, #{}\n", r, ctx & 0xffff);
        for sh in [16, 32, 48] {
            s += &format!("movk {}, #{}, lsl #{}\n", r, (ctx >> sh) & 0xffff, sh);
        }
        s
    }

    /// (call trampoline main part, its recovery part, bench loop)
    #[cfg(target_arch = "aarch64")]
    fn tramp_text(c: u64) -> (String, String, String) {
        let mut m = ld_ctx("x16", c);
        for (i, r) in SAVED_X.iter().enumerate() {
            m += &format!("str {}, [x16, #{}]\n", r, O_HOST_X + 8 * i);
        }
        m += &format!("str x29, [x16, #{}]\nstr x30, [x16, #{}]\n", O_HOST_X + 80, O_HOST_X + 88);
        for (i, r) in SAVED_D.iter().enumerate() {
            m += &format!("str {}, [x16, #{}]\n", r, O_HOST_D + 8 * i);
        }
        m += &format!("mov x17, sp\nstr x17, [x16, #{}]\n", O_HOST_SP);
        for (i, r) in SAVED_X.iter().enumerate() {
            m += &format!("ldr {}, [x16, #{}]\n", r, O_CAN_X + 8 * i);
        }
        for (i, r) in SAVED_D.iter().enumerate() {
            m += &format!("ldr {}, [x16, #{}]\n", r, O_CAN_D + 8 * i);
        }
        for i in 0..8 {
            m += &format!("ldr d{}, [x16, #{}]\n", i, O_FARGS + 8 * i);
        }
        m += &format!("ldr x17, [x16, #{}]\n", O_FN);
        for i in 0..8 {
            m += &format!("ldr x{}, [x16, #{}]\n", i, O_IARGS + 8 * i);
        }
        m += &format!("str x16, [x16, #{}]\nblr x17\n", O_ACTIVE);
        m += &ld_ctx("x16", c);
        m += &format!("str x0, [x16, #{}]\nstr x1, [x16, #{}]\n", O_RET_I, O_RET_I + 8);
        m += &format!("str d0, [x16, #{}]\nstr d1, [x16, #{}]\n", O_RET_F, O_RET_F + 8);
        m += &format!("mov x17, sp\nstr x17, [x16, #{}]\nstr x29, [x16, #{}]\n", O_OBS_SP, O_OBS_FP);
        for (i, r) in SAVED_X.iter().enumerate() {
            m += &format!("str {}, [x16, #{}]\n", r, O_OBS_X + 8 * i);
        }
        for (i, r) in SAVED_D.iter().enumerate() {
            m += &format!("str {}, [x16, #{}]\n", r, O_OBS_D + 8 * i);
        }
        let mut r = ld_ctx("x16", c);
        r += &format!("str xzr, [x16, #{}]\n", O_ACTIVE);
        r += &format!("ldr x17, [x16, #{}]\nmov sp, x17\n", O_HOST_SP);
        for (i, reg) in SAVED_X.iter().enumerate() {
            r += &format!("ldr {}, [x16, #{}]\n", reg, O_HOST_X + 8 * i);
        }
        r += &format!("ldr x29, [x16, #{}]\nldr x30, [x16, #{}]\n", O_HOST_X + 80, O_HOST_X + 88);
        for (i, reg) in SAVED_D.iter().enumerate() {
            r += &format!("ldr {}, [x16, #{}]\n", reg, O_HOST_D + 8 * i);
        }
        r += "ret\n";
        let mut b = String::from("stp x29, x30, [sp, #-32]!\nmov x29, sp\nstp x19, x20, [sp, #16]\n");
        b += &ld_ctx("x19", c);
        b += &format!("ldr x20, [x19, #{}]\n1:\n", O_ITERS);
        for i in 0..8 {
            b += &format!("ldr d{}, [x19, #{}]\n", i, O_FARGS + 8 * i);
        }
        for i in 0..8 {
            b += &format!("ldr x{}, [x19, #{}]\n", i, O_IARGS + 8 * i);
        }
        b += &format!("ldr x17, [x19, #{}]\nblr x17\nsubs x20, x20, #1\nb.ne 1b\n", O_BENCH_FN);
        b += "ldp x19, x20, [sp, #16]\nldp x29, x30, [sp], #32\nret\n";
        (m, r, b)
    }

    #[cfg(target_arch = "x86_64")]
    const IREGS: [&str; 6] = ["rdi", "rsi", "rdx", "rcx", "r8", "r9"];

    #[cfg(target_arch = "x86_64")]
    fn tramp_text(c: u64) -> (String, String, String) {
        let mut m = format!("movabs r11, {}\n", c);
        for (i, r) in SAVED_X.iter().enumerate() {
            m += &format!("mov qword ptr [r11 + {}], {}\n", O_HOST_X + 8 * i, r);
        }
        m += &format!("mov qword ptr [r11 + {}], rsp\n", O_HOST_SP);
        for (i, r) in SAVED_X.iter().enumerate() {
            m += &format!("mov {}, qword ptr [r11 + {}]\n", r, O_CAN_X + 8 * i);
        }
        for i in 0..8 {
            m += &format!("movsd xmm{}, qword ptr [r11 + {}]\n", i, O_FARGS + 8 * i);
        }
        for (i, r) in IREGS.iter().enumerate() {
            m += &format!("mov {}, qword ptr [r11 + {}]\n", r, O_IARGS + 8 * i);
        }
        m += &format!("mov qword ptr [r11 + {}], r11\n", O_ACTIVE);
        m += &format!("mov r10, qword ptr [r11 + {}]\nsub rsp, 8\ncall r10\n", O_FN);
        m += &format!("movabs r11, {}\n", c);
        m += &format!("mov qword ptr [r11 + {}], rax\nmov qword ptr [r11 + {}], rdx\n", O_RET_I, O_RET_I + 8);
        m += &format!("movsd qword ptr [r11 + {}], xmm0\nmovsd qword ptr [r11 + {}], xmm1\n", O_RET_F, O_RET_F + 8);
        m += &format!("mov qword ptr [r11 + {}], rsp\n", O_OBS_SP);
        for (i, r) in SAVED_X.iter().enumerate() {
            m += &format!("mov qword ptr [r11 + {}], {}\n", O_OBS_X + 8 * i, r);
        }
        let mut r = format!("movabs r11, {}\nmov qword ptr [r11 + {}], 0\nmov rsp, qword ptr [r11 + {}]\n", c, O_ACTIVE, O_HOST_SP);
        for (i, reg) in SAVED_X.iter().enumerate() {
            r += &format!("mov {}, qword ptr [r11 + {}]\n", reg, O_HOST_X + 8 * i);
        }
        r += "ret\n";
        let mut b = format!("push rbx\npush r12\nsub rsp, 8\nmovabs rbx, {}\nmov r12, qword ptr [rbx + {}]\n2:\n", c, O_ITERS);
        for i in 0..8 {
            b += &format!("movsd xmm{}, qword ptr [rbx + {}]\n", i, O_FARGS + 8 * i);
        }
        for (i, reg) in IREGS.iter().enumerate() {
            b += &format!("mov {}, qword ptr [rbx + {}]\n", reg, O_IARGS + 8 * i);
        }
        b += &format!("mov r10, qword ptr [rbx + {}]\ncall r10\nsub r12, 1\njnz 2b\n", O_BENCH_FN);
        b += "add rsp, 8\npop r12\npop rbx\nret\n";
        (m, r, b)
    }

    struct Tramps {
        call: ExecMem,
        recover: u64,
        bench: ExecMem,
    }

    fn tramps() -> Result<&'static Tramps, String> {
        static T: std::sync::OnceLock<Result<Tramps, String>> = std::sync::OnceLock::new();
        T.get_or_init(|| {
            let _kept = crate::zone_alloc::kept();
            let (m, r, b) = tramp_text(ctx() as u64);
            let main = super::assemble_plain(&m)?;
            let full = super::assemble_plain(&format!("{}{}", m, r))?;
            let call = ExecMem::new(&full, |_, _| Ok(()))?;
            let recover = call.addr() + main.len() as u64;
            let bench = ExecMem::new(&super::assemble_plain(&b)?, |_, _| Ok(()))?;
            Ok(Tramps { call, recover, bench })
        })
        .as_ref()
        .map_err(|e| e.clone())
    }

    // ------------------------------------------------------------------ faults

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod sig {
        pub const SIGILL: i32 = 4;
        pub const SIGBUS: i32 = 7;
        pub const SIGURG: i32 = 23;
        pub const UNBLOCK: i32 = 1;
        pub const SETMASK: i32 = 2;
        pub const SIGFPE: i32 = 8;
        pub const SIGSEGV: i32 = 11;
        pub const SA_SIGINFO: i32 = 4;
        pub const SA_ONSTACK: i32 = 0x0800_0000;
        #[repr(C)]
        pub struct SigAction {
            pub handler: usize,
            pub mask: [u64; 16],
            pub flags: i32,
            pub pad: i32,
            pub restorer: usize,
        }
        pub fn empty(handler: usize, flags: i32) -> SigAction {
            SigAction { handler, mask: [0; 16], flags, pad: 0, restorer: 0 }
        }
        pub unsafe fn addr(info: *const u8) -> u64 {
            if info.is_null() { 0 } else { *(info.add(16) as *const u64) }
        }
        /// the interrupted pc (gregs[REG_RIP] / mcontext.pc)
        pub unsafe fn pc_slot(uc: *mut u8) -> *mut u64 {
            #[cfg(target_arch = "x86_64")]
            return uc.add(40 + 16 * 8) as *mut u64;
            #[cfg(target_arch = "aarch64")]
            return uc.add(440) as *mut u64;
        }
    }

    #[cfg(target_vendor = "apple")]
    mod sig {
        pub const SIGILL: i32 = 4;
        pub const SIGBUS: i32 = 10;
        pub const SIGURG: i32 = 16;
        pub const UNBLOCK: i32 = 2;
        pub const SETMASK: i32 = 3;
        pub const SIGFPE: i32 = 8;
        pub const SIGSEGV: i32 = 11;
        pub const SA_SIGINFO: i32 = 0x40;
        pub const SA_ONSTACK: i32 = 0x1;
        #[repr(C)]
        pub struct SigAction {
            pub handler: usize,
            pub mask: u32,
            pub flags: i32,
        }
        pub fn empty(handler: usize, flags: i32) -> SigAction {
            SigAction { handler, mask: 0, flags }
        }
        pub unsafe fn addr(info: *const u8) -> u64 {
            if info.is_null() { 0 } else { *(info.add(24) as *const u64) }
        }
        /// the interrupted pc: uc_mcontext (a pointer at 48) -> __ss (at 16) -> pc / rip
        pub unsafe fn pc_slot(uc: *mut u8) -> *mut u64 {
            let mc = *(uc.add(48) as *const *mut u8);
            #[cfg(target_arch = "aarch64")]
            return mc.add(16 + 256) as *mut u64;
            #[cfg(target_arch = "x86_64")]
            return mc.add(16 + 128) as *mut u64;
        }
    }

    extern "C" {
        fn sigaction(sig: i32, act: *const sig::SigAction, old: *mut sig::SigAction) -> i32;
    }

    pub(crate) const TIMEOUT: i32 = sig::SIGURG;
    const SIGS: [i32; 5] = [sig::SIGSEGV, sig::SIGBUS, sig::SIGILL, sig::SIGFPE, TIMEOUT];
    static OLD_HANDLER: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
    static OLD_FLAGS: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
    struct Armed {
        thread: AtomicUsize,
        // Odd while running, even between cases. The watchdog tags the exact generation.
        generation: AtomicU64,
        expired: AtomicU64,
    }
    static ARMED: Armed = Armed { thread: AtomicUsize::new(0), generation: AtomicU64::new(0), expired: AtomicU64::new(0) };

    fn watch(thread: usize) {
        use std::time::{Duration, Instant};
        let mut generation = ARMED.generation.load(SeqCst);
        let mut since = Instant::now();
        let limit = Duration::from_millis(100);
        while generation != u64::MAX {
            std::thread::park_timeout(limit.saturating_sub(since.elapsed()));
            let now = ARMED.generation.load(SeqCst);
            if now != generation || since.elapsed() >= limit {
                if now == generation && now & 1 != 0 {
                    ARMED.expired.store(now, SeqCst);
                    // SAFETY: this session joins us before its thread or handlers can go away.
                    unsafe { pthread_kill(thread, TIMEOUT); }
                }
                generation = now;
                since = Instant::now();
            }
        }
    }
    /// the call trampoline's recovery path
    static RECOVER: AtomicU64 = AtomicU64::new(0);

    fn handler_addr() -> usize {
        on_fault as extern "C" fn(i32, *mut u8, *mut u8) as usize
    }

    extern "C" fn on_fault(s: i32, info: *mut u8, uc: *mut u8) {
        unsafe {
            let me = pthread_self();
            if me != 0 && ARMED.thread.load(SeqCst) == me {
                // SAFETY: only this thread runs the trampoline. It publishes active
                // after saving the host frame and clears it before returning to Rust.
                if s == TIMEOUT && (ARMED.expired.load(SeqCst) != ARMED.generation.load(SeqCst)
                    || std::ptr::read_volatile(&(*ctx()).active) == 0) {
                    return;
                }
                let pc_at = sig::pc_slot(uc);
                let pc = *pc_at;
                let addr = sig::addr(info);
                {
                    let c = ctx();
                    std::ptr::write_volatile(&mut (*c).faulted, 1);
                    std::ptr::write_volatile(&mut (*c).fault_sig, s as u64);
                    std::ptr::write_volatile(&mut (*c).fault_pc, pc);
                    std::ptr::write_volatile(&mut (*c).fault_addr, addr);
                    // (a fault on the recovery path is not caught again)
                    ARMED.thread.store(0, SeqCst);
                    *pc_at = RECOVER.load(SeqCst);
                    return;
                }
            }
            if s != TIMEOUT || OLD_HANDLER[SIGS.len() - 1].load(SeqCst) > 1 {
                chain(s, info, uc);
            }
        }
    }

    /// Hands a fault that is not the armed run's to the handler this session replaced.
    unsafe fn chain(s: i32, info: *mut u8, uc: *mut u8) {
        let Some(i) = SIGS.iter().position(|&x| x == s) else { return };
        let h = OLD_HANDLER[i].load(SeqCst);
        let fl = OLD_FLAGS[i].load(SeqCst) as i32;
        match h {
            // SIG_DFL: the default action, taken when the instruction faults again
            0 => {
                let act = sig::empty(0, 0);
                sigaction(s, &act, std::ptr::null_mut());
            }
            // SIG_IGN
            1 => {}
            _ if fl & sig::SA_SIGINFO != 0 => std::mem::transmute::<usize, extern "C" fn(i32, *mut u8, *mut u8)>(h)(s, info, uc),
            _ => std::mem::transmute::<usize, extern "C" fn(i32)>(h)(s),
        }
    }

    static SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A verification session: the context and the fault handlers are its own until it ends.
    pub(crate) struct Session {
        _lock: std::sync::MutexGuard<'static, ()>,
        t: &'static Tramps,
        saved: Vec<sig::SigAction>,
        mask: Option<[u64; 16]>,
        watchdog: Option<std::thread::JoinHandle<()>>,
    }

    impl Session {
        pub(crate) fn begin() -> Result<Session, String> {
            let lock = SESSION.lock().unwrap_or_else(|e| e.into_inner());
            let t = tramps()?;
            RECOVER.store(t.recover, SeqCst);
            // Restore earlier handlers even if a later installation fails.
            let mut session = Session { _lock: lock, t, saved: Vec::new(), mask: None, watchdog: None };
            for (i, &s) in SIGS.iter().enumerate() {
                let mut act = sig::empty(handler_addr(), sig::SA_SIGINFO | sig::SA_ONSTACK);
                // Do not interrupt a synchronous fault's recovery with the watchdog.
                #[cfg(target_vendor = "apple")]
                { act.mask |= 1 << (TIMEOUT - 1); }
                #[cfg(not(target_vendor = "apple"))]
                { act.mask[0] |= 1 << (TIMEOUT - 1); }
                let mut old = sig::empty(0, 0);
                unsafe {
                    if sigaction(s, &act, &mut old) != 0 {
                        return Err(format!("sigaction({}) failed", s));
                    }
                }
                // (a session that ended badly left ours installed: keep what it replaced)
                if old.handler != handler_addr() {
                    OLD_HANDLER[i].store(old.handler, SeqCst);
                    OLD_FLAGS[i].store(old.flags as usize, SeqCst);
                }
                session.saved.push(old);
            }
            let mut mask = [0; 16];
            let mut set = [0; 16];
            set[0] = 1 << (TIMEOUT - 1);
            // SAFETY: sigset storage covers both supported libc layouts. Only
            // this thread changes its mask and Drop restores the exact old one.
            let thread = unsafe {
                if pthread_sigmask(sig::UNBLOCK, &set, &mut mask) != 0 {
                    return Err("cannot enable the verification watchdog".into());
                }
                pthread_self()
            };
            session.mask = Some(mask);
            ARMED.generation.store(0, SeqCst);
            ARMED.expired.store(0, SeqCst);
            session.watchdog = Some(std::thread::Builder::new().name("superopt-watch".into())
                .spawn(move || watch(thread)).map_err(|e| e.to_string())?);
            Ok(session)
        }

        fn arm(&self) {
            ARMED.generation.fetch_add(1, SeqCst);
            ARMED.thread.store(unsafe { pthread_self() }, SeqCst);
        }

        fn disarm(&self) {
            ARMED.thread.store(0, SeqCst);
            ARMED.generation.fetch_add(1, SeqCst);
        }

        fn load_args(&self, f: u64, iargs: &[u64; 8], fargs: &[u64; 8]) {
            let c = ctx();
            unsafe {
                std::ptr::write_volatile(&mut (*c).fn_ptr, f);
                std::ptr::write_volatile(&mut (*c).iargs, *iargs);
                std::ptr::write_volatile(&mut (*c).fargs, *fargs);
                std::ptr::write_volatile(&mut (*c).faulted, 0);
            }
        }

        fn fault(&self) -> Option<Fault> {
            let c = ctx();
            unsafe {
                (std::ptr::read_volatile(&(*c).faulted) != 0).then(|| Fault {
                    sig: std::ptr::read_volatile(&(*c).fault_sig) as i32,
                    pc: std::ptr::read_volatile(&(*c).fault_pc),
                    addr: std::ptr::read_volatile(&(*c).fault_addr),
                })
            }
        }

        /// One call of `f` with the arguments, its callee-saved registers poisoned.
        pub(crate) fn run(&self, f: u64, iargs: &[u64; 8], fargs: &[u64; 8]) -> RunOut {
            let c = ctx();
            self.load_args(f, iargs, fargs);
            unsafe {
                let mut cx = [0u64; 10];
                for (i, v) in cx.iter_mut().enumerate() {
                    *v = canary(i);
                }
                let mut cd = [0u64; 8];
                for (i, v) in cd.iter_mut().enumerate() {
                    *v = canary(16 + i);
                }
                std::ptr::write_volatile(&mut (*c).canary_x, cx);
                std::ptr::write_volatile(&mut (*c).canary_d, cd);
                self.arm();
                let t = std::mem::transmute::<u64, extern "C" fn()>(self.t.call.addr());
                t();
                self.disarm();
                let mut out = RunOut {
                    ret_i: std::ptr::read_volatile(&(*c).ret_i),
                    ret_f: std::ptr::read_volatile(&(*c).ret_f),
                    fault: self.fault(),
                    clobber: None,
                };
                if out.fault.is_some() {
                    return out;
                }
                let ox = std::ptr::read_volatile(&(*c).obs_x);
                let od = std::ptr::read_volatile(&(*c).obs_d);
                for (i, r) in SAVED_X.iter().enumerate() {
                    if ox[i] != cx[i] {
                        out.clobber = Some((r.to_string(), cx[i], ox[i]));
                        return out;
                    }
                }
                for (i, r) in SAVED_D.iter().enumerate() {
                    if od[i] != cd[i] {
                        out.clobber = Some((r.to_string(), cd[i], od[i]));
                        return out;
                    }
                }
                let host_sp = std::ptr::read_volatile(&(*c).host_sp);
                let want_sp = if cfg!(target_arch = "x86_64") { host_sp - 8 } else { host_sp };
                let sp = std::ptr::read_volatile(&(*c).obs_sp);
                if sp != want_sp {
                    out.clobber = Some((if cfg!(target_arch = "x86_64") { "rsp" } else { "sp" }.to_string(), want_sp, sp));
                    return out;
                }
                #[cfg(target_arch = "aarch64")]
                {
                    let fp = std::ptr::read_volatile(&(*c).obs_fp);
                    let host_fp = std::ptr::read_volatile(&(*c).host_x)[10];
                    if fp != host_fp {
                        out.clobber = Some(("x29".to_string(), host_fp, fp));
                    }
                }
                out
            }
        }

        /// `iters` back-to-back calls of `f`: the wall ns they took, or the fault. The bench
        /// loop runs as the call trampoline's callee (so a fault in it recovers as a run's
        /// does) and calls `f` through the context's bench word.
        pub(crate) fn bench(&self, f: u64, iargs: &[u64; 8], fargs: &[u64; 8], iters: u64) -> Result<u64, Fault> {
            let c = ctx();
            self.load_args(self.t.bench.addr(), iargs, fargs);
            unsafe {
                std::ptr::write_volatile(&mut (*c).bench_fn, f);
                std::ptr::write_volatile(&mut (*c).iters, iters.max(1));
                self.arm();
                let t = std::mem::transmute::<u64, extern "C" fn()>(self.t.call.addr());
                let t0 = std::time::Instant::now();
                t();
                let ns = t0.elapsed().as_nanos() as u64;
                self.disarm();
                match self.fault() {
                    Some(f) => Err(f),
                    None => Ok(ns),
                }
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            ARMED.thread.store(0, SeqCst);
            if let Some(watchdog) = self.watchdog.take() {
                ARMED.generation.store(u64::MAX, SeqCst);
                watchdog.thread().unpark();
                let _ = watchdog.join();
            }
            if let Some(mask) = self.mask {
                // SAFETY: begin saved this thread's mask and the sender has exited.
                unsafe { pthread_sigmask(sig::SETMASK, &mask, std::ptr::null_mut()); }
            }
            // SAFETY: this session still owns the context and no trampoline
            // is armed. Release its transient code and argument addresses.
            unsafe { std::ptr::write_volatile(ctx(), EMPTY_CTX); }
            for (&s, old) in SIGS.iter().zip(&self.saved) {
                let mut cur = sig::empty(0, 0);
                unsafe {
                    if sigaction(s, std::ptr::null(), &mut cur) == 0 && cur.handler == handler_addr() {
                        sigaction(s, old, std::ptr::null_mut());
                    }
                }
            }
        }
    }
}
