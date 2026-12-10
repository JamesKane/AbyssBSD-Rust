// SPDX-License-Identifier: BSD-2-Clause
//! The architecture seam: the CPU primitives that arch-neutral kernel
//! crates (`sys/*`, `drivers/*`, `platform/*`) need, without naming an architecture.
//!
//! Binding is static and happens at link time: this crate declares
//! `extern "Rust"` hooks, and the one `arch/<isa>` crate linked into the
//! kernel defines them (checked against the `*Fn` types below). On the
//! host, where `sys/*` crates run their unit tests, the hooks are inert:
//! one CPU, interrupts always "off".
//!
//! Richer per-architecture interfaces (page tables, trap frames, context
//! switching) are reached by the kernel crate through the concrete arch
//! crate; this crate holds only what lower layers must share.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

use core::fmt;

/// A logical CPU number, dense from 0 (the boot CPU).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CpuId(pub u32);

impl CpuId {
    /// The boot CPU.
    pub const BOOT: Self = Self(0);

    /// The number as an index.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for CpuId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cpu{}", self.0)
    }
}

/// The most CPUs the kernel supports.
pub const MAX_CPUS: usize = 64;

/// What a faulting access tried to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultAccess {
    Read,
    Write,
    Execute,
}

/// A page fault, offered to the kernel's VM before it is treated as a
/// fixup or as fatal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageFault {
    /// The faulting address.
    pub address: u64,
    pub access: FaultAccess,
    /// From user mode.
    pub user: bool,
    /// From kernel code allowed to fault (a user-copy routine).
    pub in_copy: bool,
    /// Interrupts were enabled where the fault happened, so resolving it
    /// may sleep.
    pub interrupts_enabled: bool,
}

/// Saved callee-saved register state of a thread that is not running.
/// The layout is the arch crate's business; 16 words fit both ISAs.
#[repr(C, align(16))]
#[derive(Clone, Debug, Default)]
pub struct Context {
    regs: [u64; 16],
}

impl Context {
    /// The raw words, for the arch crate that defines their meaning.
    pub fn words_mut(&mut self) -> &mut [u64; 16] {
        &mut self.regs
    }

    /// The frame pointer saved at the switch (`rbp`, `x29`): where a walk
    /// of a switched-out thread's kernel stack starts. Word layouts are
    /// the arch crates' (x86_64: `rbx, rbp, ...`; aarch64: `x19..x28,
    /// x29, ...`).
    #[must_use]
    pub const fn frame_pointer(&self) -> u64 {
        #[cfg(target_arch = "aarch64")]
        let fp = self.regs[10];
        #[cfg(not(target_arch = "aarch64"))]
        let fp = self.regs[1];
        fp
    }

    /// As [`Context::frame_pointer`], for a context whose thread another
    /// CPU may switch meanwhile: one volatile load of the word through
    /// the pointer, with no reference to the context. The value may be
    /// the one of an earlier or a later switch.
    ///
    /// # Safety
    /// `this` must point at a `Context` that stays allocated for the
    /// call. Nothing is asked about who writes it.
    #[must_use]
    pub unsafe fn frame_pointer_racy(this: *const Self) -> u64 {
        #[cfg(target_arch = "aarch64")]
        const WORD: usize = 10;
        #[cfg(not(target_arch = "aarch64"))]
        const WORD: usize = 1;
        // SAFETY: the word is inside the context, which is allocated by
        // this function's contract; the load is volatile, so a store by
        // the switch code on another CPU (assembly, a whole aligned
        // word) gives the old or the new value, not a torn one.
        unsafe { (&raw const (*this).regs[WORD]).read_volatile() }
    }
}

/// A new thread's first function: called with the argument given to
/// [`Context::init`], on the fresh stack, with interrupts masked.
pub type ThreadEntry = extern "C" fn(usize) -> !;

impl Context {
    /// A context that, when switched to, calls `entry(arg)` on the stack
    /// whose top (16-byte aligned) is `stack_top`.
    #[must_use]
    pub fn init(stack_top: u64, entry: ThreadEntry, arg: usize) -> Self {
        #[cfg_attr(not(target_os = "none"), allow(unused_mut))]
        let mut c = Self::default();
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            abyss_hal_context_init(&mut c, stack_top, entry, arg);
        }
        #[cfg(not(target_os = "none"))]
        let _ = (stack_top, entry, arg);
        c
    }
}

/// Saves the current thread's registers into `from` and resumes `to`.
/// Returns when something switches back to `from`.
///
/// # Safety
///
/// Interrupts must be masked. `to` must hold a context saved by this
/// function or made by [`Context::init`], whose stack is still mapped and
/// not in use by any other CPU, and `from` must stay valid until it is
/// resumed.
pub unsafe fn switch(from: *mut Context, to: *const Context) {
    // SAFETY: per the caller's contract; the symbol is the arch crate's
    // assembly routine with this C signature.
    #[cfg(target_os = "none")]
    unsafe {
        abyss_context_switch(from, to);
    }
    #[cfg(not(target_os = "none"))]
    {
        let _ = (from, to);
        unimplemented!("context switching needs a kernel target");
    }
}

/// The per-CPU pointer the kernel keeps for this CPU (null until set).
#[inline]
#[must_use]
pub fn cpu_local() -> *mut () {
    #[cfg(target_os = "none")]
    // SAFETY: defined by the linked arch crate with this signature.
    return unsafe { abyss_hal_cpu_local() };
    #[cfg(not(target_os = "none"))]
    core::ptr::null_mut()
}

/// Sets this CPU's kernel per-CPU pointer.
///
/// # Safety
///
/// `p` must stay valid for as long as anything on this CPU may read it.
pub unsafe fn set_cpu_local(p: *mut ()) {
    #[cfg(target_os = "none")]
    // SAFETY: defined by the linked arch crate with this signature.
    unsafe {
        abyss_hal_set_cpu_local(p);
    }
    #[cfg(not(target_os = "none"))]
    let _ = p;
}

/// A pause between looks at something another CPU is about to change
/// (FreeBSD's `cpu_spinwait`): `PAUSE` on amd64, `YIELD` on arm64. Rust's
/// own hint is `ISB` on arm64, many times longer, which stretched every
/// lock's backoff and the idle loop's spin past FreeBSD's.
#[inline(always)]
pub fn spin_hint() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `YIELD` is a hint with no effect on memory or registers.
    unsafe {
        core::arch::asm!("yield", options(nomem, nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    core::hint::spin_loop();
}

/// Atomics for contended words.
///
/// The arm64 kernel is built for ARMv8.0, whose atomics are
/// exclusive-load and exclusive-store loops: fastest alone, but two CPUs
/// after one word keep failing each other's stores. Where the CPUs have
/// the ARMv8.1 atomics (FEAT_LSE), [`cas`] uses the single compare-and-swap
/// instruction instead, as FreeBSD selects its atomics at boot. A lock's
/// first try stays the plain one; its retries, which only run when the
/// word is contended, come here.
pub mod atomic {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Whether every CPU has FEAT_LSE.
    static LSE: AtomicBool = AtomicBool::new(false);

    /// Records whether this CPU has FEAT_LSE: used only if the boot CPU
    /// has it and no later CPU lacks it. Called by the architecture as
    /// each CPU starts, the boot CPU first.
    ///
    /// For the architecture crate only, with what the CPU's identification
    /// registers say: the instructions below are used on this word alone.
    /// A `true` for a CPU without them is an undefined-instruction trap in
    /// the kernel at the next contended lock (a crash, not a stray memory
    /// access).
    pub fn cpu_has_lse(boot: bool, has: bool) {
        if boot || !has {
            LSE.store(has, Ordering::Relaxed);
        }
    }

    /// Whether [`cas`] uses the ARMv8.1 instruction.
    #[must_use]
    pub fn lse() -> bool {
        LSE.load(Ordering::Relaxed)
    }

    /// Compare-and-swap for a retry on a contended word: `new` if it holds
    /// `old`, and the value found either way, with acquire and release
    /// ordering. Never fails spuriously.
    ///
    /// # Errors
    ///
    /// The value found, when it was not `old`.
    #[inline]
    pub fn cas(a: &AtomicUsize, old: usize, new: usize) -> Result<usize, usize> {
        #[cfg(target_arch = "aarch64")]
        if LSE.load(Ordering::Relaxed) {
            let mut found = old;
            // SAFETY: `CASAL` on the atomic's own word, which is valid and
            // aligned. `LSE` says every CPU has the instruction, as far as
            // `cpu_has_lse` was told the truth; where it was not, this
            // traps as an undefined instruction and touches no memory.
            unsafe {
                core::arch::asm!(
                    ".arch_extension lse",
                    "casal {found}, {new}, [{p}]",
                    found = inout(reg) found,
                    new = in(reg) new,
                    p = in(reg) a.as_ptr(),
                    options(nostack, preserves_flags),
                );
            }
            return if found == old { Ok(old) } else { Err(found) };
        }
        a.compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
    }

    /// Adds `v` to the word with acquire ordering and returns the value it
    /// held: one wait-free instruction on amd64 (`LOCK XADD`), and where
    /// the CPUs have FEAT_LSE on arm64 (`LDADDA`). The ARMv8.0 loop
    /// ([`cas`]'s reason) is what a plain `fetch_add` becomes elsewhere.
    #[inline]
    pub fn fetch_add_acquire(a: &AtomicUsize, v: usize) -> usize {
        #[cfg(target_arch = "aarch64")]
        if LSE.load(Ordering::Relaxed) {
            let old: usize;
            // SAFETY: `LDADDA` on the atomic's own word, which is valid and
            // aligned; `LSE` says every CPU has the instruction (as in
            // `cas`).
            unsafe {
                core::arch::asm!(
                    ".arch_extension lse",
                    "ldadda {v}, {old}, [{p}]",
                    v = in(reg) v,
                    old = out(reg) old,
                    p = in(reg) a.as_ptr(),
                    options(nostack, preserves_flags),
                );
            }
            return old;
        }
        a.fetch_add(v, Ordering::Acquire)
    }

    /// Subtracts `v` from the word with release ordering and returns the
    /// value it held (see [`fetch_add_acquire`]; `LDADDL` of `-v` with LSE).
    #[inline]
    pub fn fetch_sub_release(a: &AtomicUsize, v: usize) -> usize {
        #[cfg(target_arch = "aarch64")]
        if LSE.load(Ordering::Relaxed) {
            let old: usize;
            // SAFETY: as in `fetch_add_acquire`, with `LDADDL`.
            unsafe {
                core::arch::asm!(
                    ".arch_extension lse",
                    "ldaddl {v}, {old}, [{p}]",
                    v = in(reg) v.wrapping_neg(),
                    old = out(reg) old,
                    p = in(reg) a.as_ptr(),
                    options(nostack, preserves_flags),
                );
            }
            return old;
        }
        a.fetch_sub(v, Ordering::Release)
    }
}

/// What the architecture keeps per thread, at the start of every thread
/// [`set_current_thread`] names (the scheduler's thread puts it first):
/// arm64 reaches it from `SP_EL0` in one load, where per-CPU data takes
/// two, which a preemption could split. The critical-section depth and
/// the owed preemption live here there, as FreeBSD keeps `td_critnest`
/// and `td_owepreempt` per thread; the scheduler never switches in a
/// critical section, so each thread's depth is its own. Only the thread
/// itself, and interrupt handlers on its CPU (whose sections balance),
/// touch it: plain loads and stores.
#[repr(C)]
#[derive(Debug, Default)]
pub struct ThreadLocal {
    /// Critical-section depth.
    pub critical: core::sync::atomic::AtomicU32,
    /// A preemption is owed.
    pub owed: core::sync::atomic::AtomicU32,
}

impl ThreadLocal {
    /// A thread's, at its start: in no section, owing nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            critical: core::sync::atomic::AtomicU32::new(0),
            owed: core::sync::atomic::AtomicU32::new(0),
        }
    }
}

/// The running thread's pointer, as last set on this CPU by
/// [`set_current_thread`] (null until then). Safe to call with interrupts
/// enabled: a preemption cannot make it return another CPU's thread.
#[inline]
#[must_use]
pub fn current_thread() -> *const () {
    #[cfg(target_os = "none")]
    // SAFETY: defined by the linked arch crate with this signature.
    return unsafe { abyss_hal_current_thread() };
    #[cfg(not(target_os = "none"))]
    core::ptr::null()
}

/// Records the thread now running on this CPU.
///
/// # Safety
///
/// Call with interrupts masked, as part of a context switch; `p` must
/// stay valid while it runs here (readers of [`current_thread`] trust it),
/// and start with a [`ThreadLocal`].
pub unsafe fn set_current_thread(p: *const ()) {
    #[cfg(target_os = "none")]
    // SAFETY: defined by the linked arch crate with this signature.
    unsafe {
        abyss_hal_set_current_thread(p);
    }
    #[cfg(not(target_os = "none"))]
    let _ = p;
}

/// Waits until an interrupt is pending. Call with interrupts masked; it
/// returns with them masked, possibly after servicing the interrupt.
///
/// Like [`irq::enable`], it lets interrupt handlers run, so it must not be
/// called where masked interrupts are what keeps something sound (see
/// there). The idle loop is its caller.
pub fn wait_for_interrupt() {
    #[cfg(target_os = "none")]
    // SAFETY: defined by the linked arch crate with this signature.
    unsafe {
        abyss_hal_wait_for_interrupt();
    }
}

/// FP/SIMD register state, saved and restored for threads that use it
/// (the kernel itself is soft-float).
pub mod fpu {
    /// Bytes in a save area.
    #[must_use]
    pub fn area_size() -> usize {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        return unsafe { super::abyss_hal_fpu_size() };
        #[cfg(not(target_os = "none"))]
        0
    }

    /// The alignment save areas need.
    pub const ALIGN: usize = 64;

    /// Whether the registers load lazily: a thread whose state is not in
    /// them runs with the CPU set to trap its first FP/SIMD instruction
    /// ([`set_ts`]; FreeBSD's `fpudna`). amd64 only.
    pub const LAZY: bool = cfg!(target_arch = "x86_64");

    /// Sets or clears the trap on the next FP/SIMD instruction; a save or
    /// restore needs it clear. Nothing without [`LAZY`].
    pub fn set_ts(on: bool) {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            super::abyss_hal_fpu_ts(on);
        }
        #[cfg(not(target_os = "none"))]
        let _ = on;
    }

    /// Fills `area` with the initial state.
    ///
    /// # Safety
    ///
    /// `area` is [`area_size`] writable bytes aligned to [`ALIGN`].
    pub unsafe fn init(area: *mut u8) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_fpu_init(area);
        }
        #[cfg(not(target_os = "none"))]
        let _ = area;
    }

    /// Saves this CPU's FP/SIMD registers into `area`.
    ///
    /// # Safety
    ///
    /// As for [`init`].
    pub unsafe fn save(area: *mut u8) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_fpu_save(area);
        }
        #[cfg(not(target_os = "none"))]
        let _ = area;
    }

    /// Loads this CPU's FP/SIMD registers from `area`.
    ///
    /// # Safety
    ///
    /// As for [`init`]; `area` holds a state from [`init`] or [`save`].
    pub unsafe fn restore(area: *const u8) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_fpu_restore(area);
        }
        #[cfg(not(target_os = "none"))]
        let _ = area;
    }
}

/// The CPU's AES and carry-less multiply instructions (AES-NI and
/// PCLMULQDQ; the ARMv8 cryptographic extension's AES and PMULL), for
/// `sys/crypto`. Round keys are FIPS 197 byte strings; GHASH values are
/// 16-byte blocks as GCM writes them.
///
/// Every routine needs a kernel FP/SIMD section (`sched::simd`): it
/// changes vector registers the current thread may own.
pub mod crypto {
    /// Whether this CPU has the instructions (false on the host).
    #[must_use]
    pub fn available() -> bool {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        return unsafe { super::abyss_hal_crypto_available() };
        #[cfg(not(target_os = "none"))]
        false
    }

    /// Encrypts `blocks` blocks at `data` in place.
    ///
    /// # Safety
    ///
    /// [`available`]; in a kernel FP/SIMD section; `rk` holds
    /// `16 * (rounds + 1)` bytes and `data` `16 * blocks`; `rounds` is 10,
    /// 12, or 14.
    pub unsafe fn aes_ecb_encrypt(rk: *const u8, rounds: usize, data: *mut u8, blocks: usize) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_aes_ecb_encrypt(rk, rounds, data, blocks);
        }
        #[cfg(not(target_os = "none"))]
        let _ = (rk, rounds, data, blocks);
    }

    /// XORs `blocks` blocks at `data` with the keystream from the counter
    /// block `ctr`, whose last 32 bits (big-endian) advance per block.
    ///
    /// # Safety
    ///
    /// As for [`aes_ecb_encrypt`]; `ctr` is 16 writable bytes.
    pub unsafe fn aes_ctr32(
        rk: *const u8,
        rounds: usize,
        ctr: *mut u8,
        data: *mut u8,
        blocks: usize,
    ) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_aes_ctr32(rk, rounds, ctr, data, blocks);
        }
        #[cfg(not(target_os = "none"))]
        let _ = (rk, rounds, ctr, data, blocks);
    }

    /// CBC-encrypts `blocks` blocks at `data` in place from `iv`, leaving
    /// the last ciphertext block in `iv`.
    ///
    /// # Safety
    ///
    /// As for [`aes_ecb_encrypt`]; `iv` is 16 writable bytes.
    pub unsafe fn aes_cbc_encrypt(
        rk: *const u8,
        rounds: usize,
        iv: *mut u8,
        data: *mut u8,
        blocks: usize,
    ) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_aes_cbc_encrypt(rk, rounds, iv, data, blocks);
        }
        #[cfg(not(target_os = "none"))]
        let _ = (rk, rounds, iv, data, blocks);
    }

    /// CBC-decrypts likewise, with the equivalent inverse cipher's round
    /// keys `dk`.
    ///
    /// # Safety
    ///
    /// As for [`aes_cbc_encrypt`].
    pub unsafe fn aes_cbc_decrypt(
        dk: *const u8,
        rounds: usize,
        iv: *mut u8,
        data: *mut u8,
        blocks: usize,
    ) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_aes_cbc_decrypt(dk, rounds, iv, data, blocks);
        }
        #[cfg(not(target_os = "none"))]
        let _ = (dk, rounds, iv, data, blocks);
    }

    /// Folds `blocks` blocks at `data` into `y` with hash key `h`.
    ///
    /// # Safety
    ///
    /// [`available`]; in a kernel FP/SIMD section; `h` is 16 bytes, `y`
    /// 16 writable bytes, and `data` `16 * blocks` bytes.
    pub unsafe fn ghash(h: *const u8, y: *mut u8, data: *const u8, blocks: usize) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_ghash(h, y, data, blocks);
        }
        #[cfg(not(target_os = "none"))]
        let _ = (h, y, data, blocks);
    }
}

/// Per-thread state of user mode that the scheduler switches: where traps
/// from user mode enter the kernel, and the user's thread pointer (TLS).
pub mod user {
    /// Sets the kernel stack traps from user mode switch to (x86_64's TSS
    /// `rsp0`; aarch64 needs nothing: `SP_EL1` stays the thread's).
    ///
    /// # Safety
    ///
    /// Call with interrupts masked, for the thread about to run here;
    /// `top` is the top of its kernel stack.
    pub unsafe fn set_kernel_stack(top: u64) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_set_kernel_stack(top);
        }
        #[cfg(not(target_os = "none"))]
        let _ = top;
    }

    /// This CPU's user thread pointer (`FS` base; `TPIDR_EL0`).
    #[must_use]
    pub fn tls() -> u64 {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        return unsafe { super::abyss_hal_user_tls() };
        #[cfg(not(target_os = "none"))]
        0
    }

    /// Sets this CPU's user thread pointer.
    ///
    /// # Safety
    ///
    /// Call for the thread running (or about to run) here; the kernel
    /// itself does not use the register.
    pub unsafe fn set_tls(v: u64) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_set_user_tls(v);
        }
        #[cfg(not(target_os = "none"))]
        let _ = v;
    }

    /// Words of a thread's hardware debug state ([`load_debug`]): amd64 keeps `DR0` to `DR3`,
    /// `DR6` and `DR7` in the first six; arm64 keeps `struct dbreg`'s 520 bytes (FreeBSD's layout).
    pub const DEBUG_WORDS: usize = 65;

    /// Loads the user's hardware breakpoints and watchpoints into this CPU.
    ///
    /// # Safety
    ///
    /// Call with interrupts masked, for the thread about to run here, with a state the kernel
    /// validated (user addresses only, no reserved bits).
    pub unsafe fn load_debug(words: &[u64; DEBUG_WORDS]) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_load_debug(words.as_ptr());
        }
        #[cfg(not(target_os = "none"))]
        let _ = words;
    }

    /// Turns this CPU's hardware breakpoints and watchpoints off.
    ///
    /// # Safety
    ///
    /// Call with interrupts masked.
    pub unsafe fn clear_debug() {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_clear_debug();
        }
    }

    /// This CPU's second user thread register: amd64's GS base; arm64 has
    /// none (0).
    #[must_use]
    pub fn tls2() -> u64 {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        return unsafe { super::abyss_hal_user_tls2() };
        #[cfg(not(target_os = "none"))]
        0
    }

    /// Sets this CPU's second user thread register.
    ///
    /// # Safety
    ///
    /// As for [`set_tls`].
    pub unsafe fn set_tls2(v: u64) {
        #[cfg(target_os = "none")]
        // SAFETY: per the contract.
        unsafe {
            super::abyss_hal_set_user_tls2(v);
        }
        #[cfg(not(target_os = "none"))]
        let _ = v;
    }
}

/// Signature of `abyss_hal_set_kernel_stack`, `abyss_hal_set_user_tls`.
pub type SetU64Fn = unsafe fn(u64);
/// Signature of `abyss_hal_user_tls`.
pub type GetU64Fn = fn() -> u64;

/// Signature of `abyss_hal_crypto_available`.
pub type CryptoAvailableFn = fn() -> bool;

/// Signature of `abyss_hal_fpu_size`.
pub type FpuSizeFn = fn() -> usize;
/// Signature of `abyss_hal_fpu_init`, `abyss_hal_fpu_save`.
pub type FpuAreaFn = unsafe fn(*mut u8);
/// Signature of `abyss_hal_fpu_restore`.
pub type FpuRestoreFn = unsafe fn(*const u8);
/// Signature of `abyss_hal_fpu_ts`.
pub type FpuTsFn = fn(bool);

/// Signature of `abyss_hal_context_init`.
pub type ContextInitFn = fn(&mut Context, u64, ThreadEntry, usize);
/// Signature of `abyss_hal_cpu_local`.
pub type CpuLocalFn = fn() -> *mut ();
/// Signature of `abyss_hal_set_cpu_local`.
pub type SetCpuLocalFn = fn(*mut ());
/// Signature of `abyss_hal_wait_for_interrupt`.
pub type WaitForInterruptFn = fn();
/// Signature of `abyss_hal_critical_enter`.
pub type CriticalEnterFn = fn();
/// Signature of `abyss_hal_critical_exit`: true when the outermost section
/// ended.
pub type CriticalExitFn = fn() -> bool;
/// Signature of `abyss_hal_critical_depth`.
pub type CriticalDepthFn = fn() -> u32;
/// Signature of `abyss_hal_owe_preempt`.
pub type OwePreemptFn = fn(bool);
/// Signature of `abyss_hal_preempt_owed`.
pub type PreemptOwedFn = fn() -> bool;
/// Signature of `abyss_hal_interrupt_nest`: adds `delta` to this CPU's
/// interrupt nesting and returns the new value.
pub type InterruptNestFn = fn(i32) -> u32;
/// Signature of `abyss_hal_current_thread`.
pub type CurrentThreadFn = fn() -> *const ();
/// Signature of `abyss_hal_set_current_thread`.
pub type SetCurrentThreadFn = fn(*const ());

/// Signature of `abyss_hal_irq_disable`: masks interrupts on this CPU and
/// returns whether they were enabled.
pub type IrqDisableFn = fn() -> bool;
/// Signature of `abyss_hal_irq_enable`: unmasks interrupts on this CPU.
pub type IrqEnableFn = fn();
/// Signature of `abyss_hal_irq_mask`: masks interrupts on this CPU, with
/// no state to give back.
pub type IrqMaskFn = fn();
/// Signature of `abyss_hal_cpu_id`: the current CPU's number.
pub type CpuIdFn = fn() -> u32;

#[cfg(target_os = "none")]
unsafe extern "Rust" {
    fn abyss_hal_irq_disable() -> bool;
    fn abyss_hal_irq_enable();
    fn abyss_hal_irq_mask();
    fn abyss_hal_cpu_id() -> u32;
    fn abyss_hal_context_init(c: &mut Context, stack_top: u64, entry: ThreadEntry, arg: usize);
    fn abyss_hal_cpu_local() -> *mut ();
    fn abyss_hal_set_cpu_local(p: *mut ());
    fn abyss_hal_wait_for_interrupt();
    fn abyss_hal_current_thread() -> *const ();
    fn abyss_hal_critical_enter();
    fn abyss_hal_critical_exit() -> bool;
    fn abyss_hal_critical_depth() -> u32;
    fn abyss_hal_owe_preempt(owed: bool);
    fn abyss_hal_preempt_owed() -> bool;
    fn abyss_hal_interrupt_nest(delta: i32) -> u32;
    fn abyss_hal_set_current_thread(p: *const ());
    fn abyss_hal_fpu_size() -> usize;
    fn abyss_hal_fpu_init(area: *mut u8);
    fn abyss_hal_fpu_save(area: *mut u8);
    fn abyss_hal_fpu_restore(area: *const u8);
    fn abyss_hal_fpu_ts(on: bool);
    fn abyss_hal_crypto_available() -> bool;
    fn abyss_hal_set_kernel_stack(top: u64);
    fn abyss_hal_user_tls() -> u64;
    fn abyss_hal_set_user_tls(v: u64);
    fn abyss_hal_load_debug(words: *const u64);
    fn abyss_hal_clear_debug();
    fn abyss_hal_user_tls2() -> u64;
    fn abyss_hal_set_user_tls2(v: u64);
}

#[cfg(target_os = "none")]
unsafe extern "C" {
    fn abyss_context_switch(from: *mut Context, to: *const Context);
    fn abyss_aes_ecb_encrypt(rk: *const u8, rounds: usize, data: *mut u8, blocks: usize);
    fn abyss_aes_ctr32(rk: *const u8, rounds: usize, ctr: *mut u8, data: *mut u8, blocks: usize);
    fn abyss_aes_cbc_encrypt(
        rk: *const u8,
        rounds: usize,
        iv: *mut u8,
        data: *mut u8,
        blocks: usize,
    );
    fn abyss_aes_cbc_decrypt(
        dk: *const u8,
        rounds: usize,
        iv: *mut u8,
        data: *mut u8,
        blocks: usize,
    );
    fn abyss_ghash(h: *const u8, y: *mut u8, data: *const u8, blocks: usize);
}

/// Critical sections: preemption held off on this CPU without masking
/// interrupts (FreeBSD's `critical_enter`). Masking interrupts is costly on
/// some CPUs (about 12 ns a pair on Alder Lake under bhyve); a critical
/// section is a per-CPU counter changed with one instruction.
///
/// An interrupt that wants to preempt inside a critical section records
/// that it owes one ([`owe_preempt`]); leaving the outermost section then
/// runs the scheduler's handler ([`set_preempt_handler`]). Code in a
/// critical section must not sleep. Interrupt handlers may still run, so
/// per-CPU data used in a critical section must not be touched from
/// interrupt context (see [`crate::interrupt::active`]).
pub mod critical {
    use core::sync::atomic::{AtomicPtr, Ordering};

    static HANDLER: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

    /// Enters a critical section (nests).
    #[inline]
    pub fn enter() {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            super::abyss_hal_critical_enter();
        }
    }

    /// Leaves a critical section; at the outermost level, runs an owed
    /// preemption.
    #[inline]
    pub fn exit() {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        if unsafe { super::abyss_hal_critical_exit() } && unsafe { super::abyss_hal_preempt_owed() }
        {
            let h = HANDLER.load(Ordering::Acquire);
            if !h.is_null() {
                // SAFETY: only `set_preempt_handler` stores here, a `fn()`.
                let f: fn() = unsafe { core::mem::transmute::<*mut (), fn()>(h) };
                f();
            }
        }
    }

    /// The nesting depth on this CPU.
    #[inline]
    #[must_use]
    pub fn depth() -> u32 {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        return unsafe { super::abyss_hal_critical_depth() };
        #[cfg(not(target_os = "none"))]
        0
    }

    /// Records (or clears) an owed preemption on this CPU. Interrupts must
    /// be masked.
    #[inline]
    pub fn owe_preempt(owed: bool) {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            super::abyss_hal_owe_preempt(owed);
        }
        #[cfg(not(target_os = "none"))]
        let _ = owed;
    }

    /// Sets what [`exit`] runs when a preemption is owed.
    pub fn set_preempt_handler(f: fn()) {
        HANDLER.store(f as *mut (), Ordering::Release);
    }
}

/// Interrupt-context tracking, maintained by the kernel's dispatcher.
pub mod interrupt {
    /// An interrupt handler starts on this CPU (interrupts masked).
    #[inline]
    pub fn enter() {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            super::abyss_hal_interrupt_nest(1);
        }
    }

    /// The handler is done (interrupts masked).
    #[inline]
    pub fn exit() {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            super::abyss_hal_interrupt_nest(-1);
        }
    }

    /// Whether this CPU is running an interrupt handler. In thread context
    /// a racing migration can make this read another CPU's state and
    /// answer true; callers only use a true answer to take a slower, safe
    /// path.
    #[inline]
    #[must_use]
    pub fn active() -> bool {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        return unsafe { super::abyss_hal_interrupt_nest(0) } != 0;
        #[cfg(not(target_os = "none"))]
        false
    }
}

/// Interrupt masking on the current CPU.
pub mod irq {
    /// Interrupt state saved by [`disable`]; restore it with [`restore`].
    #[must_use = "interrupts stay masked until the state is restored"]
    #[derive(Debug)]
    pub struct Saved {
        were_enabled: bool,
    }

    /// Masks interrupts, returning the previous state.
    #[inline]
    pub fn disable() -> Saved {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        let were_enabled = unsafe { super::abyss_hal_irq_disable() };
        #[cfg(not(target_os = "none"))]
        let were_enabled = false;
        Saved { were_enabled }
    }

    /// Masks interrupts and keeps nothing: for the end of a system call,
    /// which goes back to user mode with them on whatever they were (a
    /// bare `cli`, not the flags' save [`disable`] makes).
    #[inline]
    pub fn mask() {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            super::abyss_hal_irq_mask();
        }
    }

    /// Restores the state [`disable`] saved.
    #[inline]
    pub fn restore(saved: Saved) {
        if saved.were_enabled {
            // SAFETY: as above.
            #[cfg(target_os = "none")]
            unsafe {
                super::abyss_hal_irq_enable();
            }
        }
    }

    /// Unmasks interrupts unconditionally (a new thread's first step).
    ///
    /// A safe function that other code's safety rests on: wherever a
    /// `// SAFETY:` comment in the kernel says "interrupts are masked" (a
    /// reference to per-CPU data, `set_kernel_stack`, [`switch`](super::switch)),
    /// nothing may call this, [`restore`] of an older state, or
    /// [`wait_for_interrupt`](super::wait_for_interrupt) until that region
    /// ends. Call it only where the caller itself knows no such region is
    /// open: a new thread's first step, or the end of a region the caller
    /// began.
    #[inline]
    pub fn enable() {
        #[cfg(target_os = "none")]
        // SAFETY: defined by the linked arch crate with this signature.
        unsafe {
            super::abyss_hal_irq_enable();
        }
    }

    /// Whether `saved` recorded interrupts as enabled.
    #[must_use]
    pub fn were_enabled(saved: &Saved) -> bool {
        saved.were_enabled
    }
}

/// The current CPU. Only stable while the caller cannot migrate
/// (interrupts masked, or preemption disabled).
#[inline]
#[must_use]
pub fn cpu_id() -> CpuId {
    #[cfg(target_os = "none")]
    // SAFETY: defined by the linked arch crate with this signature.
    let id = unsafe { abyss_hal_cpu_id() };
    #[cfg(not(target_os = "none"))]
    let id = 0;
    CpuId(id)
}

/// Ordering between the CPU and DMA-capable devices (DRIVER-MODEL.md
/// §8.2): what a driver needs around descriptors it shares with a device
/// in coherent memory, and before a doorbell register write.
///
/// On arm64, normal-memory writes are not ordered before a later device
/// write, nor are a device's descriptor fields before the word that hands
/// it over, without a barrier; on x86-64 stores to write-back memory and
/// uncached registers are already in order, so these only stop the
/// compiler. The arm64 forms are Linux's `dma_wmb`/`dma_rmb` (DMB in the
/// outer-shareable domain, where devices observe) and FreeBSD's `wmb`
/// (DSB ST).
pub mod dma {
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    use core::sync::atomic::{Ordering, fence};

    /// Orders earlier writes to DMA memory before later ones, as a device
    /// sees them: a descriptor's fields before the word that gives it to
    /// the device.
    #[inline]
    pub fn write_barrier() {
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: a barrier; no memory or register effects.
        unsafe {
            core::arch::asm!("dmb oshst", options(nostack, preserves_flags));
        }
        #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
        fence(Ordering::Release);
    }

    /// Orders an earlier read of DMA memory before later ones: the word
    /// that says a device is done with a descriptor before its other
    /// fields and its buffer.
    #[inline]
    pub fn read_barrier() {
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: a barrier; no memory or register effects.
        unsafe {
            core::arch::asm!("dmb oshld", options(nostack, preserves_flags));
        }
        #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
        fence(Ordering::Acquire);
    }

    /// Completes earlier writes to DMA memory before a later register
    /// write: what a device a doorbell tells to read memory then finds.
    #[inline]
    pub fn doorbell_barrier() {
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: a barrier; no memory or register effects.
        unsafe {
            core::arch::asm!("dsb st", options(nostack, preserves_flags));
        }
        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        // SAFETY: a barrier; no memory or register effects. x86 keeps
        // stores in program order, uncached register writes included, so
        // what the doorbell needs is that the descriptor stores have left
        // the store buffer first: `sfence`, which costs a fraction of
        // `mfence` (FreeBSD's `wmb()` on amd64 is a compiler barrier).
        unsafe {
            core::arch::asm!("sfence", options(nostack, preserves_flags));
        }
        #[cfg(not(any(
            all(target_arch = "aarch64", target_os = "none"),
            all(target_arch = "x86_64", target_os = "none")
        )))]
        {
            core::sync::atomic::compiler_fence(Ordering::SeqCst);
            fence(Ordering::SeqCst);
        }
    }
}

/// Memory whose contents the compiler knows nothing about.
pub mod mem {
    /// Makes the `len` bytes at `p` initialized without changing them:
    /// afterwards each byte holds some fixed value (whatever the memory
    /// held), and may be read or lent as `u8`. For buffers that are
    /// handed out to be overwritten (a packet's storage before a copy-in)
    /// where clearing them first would cost a pass over the data.
    ///
    /// It is an empty block of assembly that is declared able to write
    /// memory. The language treats such a block as code it cannot see
    /// that may have stored any values through the pointer it was given,
    /// so what is read afterwards is what the machine holds, not an
    /// uninitialized value; no instruction is emitted. What the bytes
    /// hold is whatever was there before (old heap contents): a caller
    /// that lets them out unwritten leaks those, which is its own defect
    /// but not undefined behavior.
    ///
    /// # Safety
    ///
    /// `p .. p + len` lies in one allocation that the caller may write
    /// and that nothing else reads or writes meanwhile (as for
    /// `ptr::write_bytes`), in ordinary kernel memory (not device
    /// registers, and not memory another agent may change under the
    /// kernel).
    #[inline(always)]
    pub unsafe fn freeze(p: *mut u8, len: usize) {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        // SAFETY: the block has no instructions. It is not marked
        // `nomem` or `readonly`, so the compiler must take it to have
        // written the caller's range, which the caller may write.
        unsafe {
            core::arch::asm!(
                "/* {p} {len} */",
                p = in(reg) p,
                len = in(reg) len,
                options(nostack, preserves_flags)
            );
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        // SAFETY: the caller may write the range.
        unsafe {
            core::ptr::write_bytes(p, 0, len);
        }
    }

    /// Copies `len` bytes from `src` to `dst`, where either may be memory that something
    /// else is changing meanwhile: a page that a program has mapped and
    /// writes from another processor. Each byte arrives as some value the
    /// source held during the copy.
    ///
    /// It is assembly, not `ptr::copy`, because the language calls a
    /// plain read that races a write undefined, whatever the machine
    /// does; what a block of assembly reads and writes is the machine's
    /// business, and the machine defines this.
    ///
    /// # Safety
    ///
    /// `src` is mapped and readable and `dst` mapped and writable for
    /// `len` bytes, of ordinary memory (not device registers). The only
    /// Rust reference to `dst`'s bytes that may be live is one that `dst`
    /// was made from (a reference to `src`'s may be: they are only
    /// read). The ranges do not overlap, or `dst` is the lower: the copy
    /// ascends (otherwise the result is unspecified bytes, though no
    /// more than that).
    #[inline]
    pub unsafe fn copy_shared(src: *const u8, dst: *mut u8, len: usize) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `REP MOVSB` over the caller's ranges, ascending (the
        // direction flag is clear in Rust code, by the ABI).
        unsafe {
            core::arch::asm!(
                "rep movsb",
                inout("rcx") len => _,
                inout("rsi") src => _,
                inout("rdi") dst => _,
                options(nostack, preserves_flags)
            );
        }
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: the kernel's own `memcpy` (`arch-aarch64-mem`), whose
        // every load and store is assembly too, 64 bytes at a time and
        // ascending, called from assembly so that the compiler sees a
        // call it knows nothing of and not a copy; the caller's ranges.
        // A C call: the registers it may change are declared.
        unsafe {
            core::arch::asm!(
                "bl memcpy",
                inout("x0") dst => _,
                inout("x1") src => _,
                inout("x2") len => _,
                clobber_abi("C"),
            );
        }
        #[cfg(all(target_arch = "aarch64", not(target_os = "none")))]
        // SAFETY: loads from the caller's source range and stores to its
        // destination range, 16 bytes and then one byte at a time,
        // ascending; unaligned accesses are allowed in programs and in
        // the loader.
        unsafe {
            core::arch::asm!(
                "2:",
                "cmp {n}, #16",
                "b.lo 3f",
                "ldp {a}, {b}, [{s}], #16",
                "stp {a}, {b}, [{d}], #16",
                "sub {n}, {n}, #16",
                "b 2b",
                "3:",
                "cbz {n}, 4f",
                "ldrb {a:w}, [{s}], #1",
                "strb {a:w}, [{d}], #1",
                "sub {n}, {n}, #1",
                "b 3b",
                "4:",
                n = inout(reg) len => _,
                s = inout(reg) src => _,
                d = inout(reg) dst => _,
                a = out(reg) _,
                b = out(reg) _,
                options(nostack)
            );
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        // SAFETY: the caller's ranges. An architecture without its own
        // copy here has the language's, and its caveat.
        unsafe {
            core::ptr::copy(src, dst, len);
        }
    }

    /// Sets the `len` bytes at `dst` to `byte`, where they may be memory
    /// that something else reads or writes meanwhile (see
    /// [`copy_shared`]).
    ///
    /// # Safety
    ///
    /// `dst` is mapped and writable for `len` bytes of ordinary memory,
    /// and the only Rust reference to them that may be live is one that
    /// `dst` was made from.
    #[inline]
    pub unsafe fn fill_shared(dst: *mut u8, byte: u8, len: usize) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `REP STOSB` over the caller's range, ascending.
        unsafe {
            core::arch::asm!(
                "rep stosb",
                inout("rcx") len => _,
                inout("rdi") dst => _,
                in("al") byte,
                options(nostack, preserves_flags)
            );
        }
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: the kernel's own `memset`, as `copy_shared` calls its
        // `memcpy`; the caller's range.
        unsafe {
            core::arch::asm!(
                "bl memset",
                inout("x0") dst => _,
                inout("x1") u64::from(byte) => _,
                inout("x2") len => _,
                clobber_abi("C"),
            );
        }
        #[cfg(all(target_arch = "aarch64", not(target_os = "none")))]
        // SAFETY: stores to the caller's range, 16 bytes and then one
        // byte at a time, ascending.
        unsafe {
            core::arch::asm!(
                "2:",
                "cmp {n}, #16",
                "b.lo 3f",
                "stp {v}, {v}, [{d}], #16",
                "sub {n}, {n}, #16",
                "b 2b",
                "3:",
                "cbz {n}, 4f",
                "strb {v:w}, [{d}], #1",
                "sub {n}, {n}, #1",
                "b 3b",
                "4:",
                n = inout(reg) len => _,
                d = inout(reg) dst => _,
                v = in(reg) u64::from(byte) * 0x0101_0101_0101_0101,
                options(nostack)
            );
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        // SAFETY: the caller's range (see `copy_shared`).
        unsafe {
            core::ptr::write_bytes(dst, byte, len);
        }
    }
}
