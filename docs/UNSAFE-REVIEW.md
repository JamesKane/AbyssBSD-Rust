# The `unsafe` review

The record of the review P11.5 asked for (PHASE11.md): for every source file with `unsafe` code
that runs on the machine (under `arch`, `boot`, `drivers`, `kernel`, `lib`, `platform`, `sys`),
what its `unsafe` code relies on and what the review found.

- **Reviewed by:** six review agents (Claude Fable 5.2), one per group of directories, each
  reading every `unsafe` block, function, implementation and assembly block of its files, with
  the callers and definitions each one's argument depends on. The findings marked BUG were then
  checked and fixed by the session's lead, and the rest resolved by four more agents, with the
  lead reading what they changed.
- **Reviewed at:** commit `e8152852` (2026-12-02). Line numbers in the findings are that
  commit's. The resolutions are in the commit that added this file.
- **Findings:** 20 BUG (a defect: undefined behaviour or a memory error that can happen), 37
  UNSOUND (a safe interface that permits misuse; no present misuse), 52 COMMENT (a `SAFETY`
  comment that was wrong, incomplete, or argued from the wrong condition). Every finding has a
  `Resolution:` line: fixed, comment corrected, documented at the site (the rule callers must
  keep, where a fix would change a signature, another crate, or a hot path), or not upheld. The
  defects are also listed in [HARDENING.md](HARDENING.md) §5.
- **The second review** (the last section of this file) read the 64 files whose `unsafe` code the
  fixes changed: 3 more BUG, 6 UNSOUND, 10 COMMENT, resolved the same way. The fixes for those
  (in `epoch.rs`, `ptrace.rs`, `thread.rs`, `console.rs`, `fixup.rs`, `time.rs`, `lock/mod.rs`)
  were then read by a third review: 5 more BUG, 3 UNSOUND, 8 COMMENT; and its fixes by a
  fourth: 4 BUG (all in test code), 3 UNSOUND, 14 COMMENT; and those by a fifth (the last
  section but one): 1 BUG and 2 UNSOUND in the test-kernel check, 2 UNSOUND in the NMI report.
  The fifth review's fixes, a few lines each, are tested and were read by the lead alone.
- **The sixth review** (the last section) read the change that closed the two interfaces left
  open below (pages reached by address, `sendfile` sending a copy) and the test of `panthor`'s
  detach: no reference over a page that others can change is left in the tree; 2 defects in
  the change and 1 in the new test, fixed. A seventh read those fixes: no memory-safety
  defect; one regression (a write-back that failed where it should wait) and a test double
  that would deadlock, fixed.
- **Open after all six** (none is a memory error that today's code can reach; the test that
  covers each is in HARDENING.md §5): the rule that an object frees no page a page table maps
  (counted and checked in test kernels); a leaked `sched::Current` (a policy rule). Closed in
  the types since the fifth review: `PageOps::access` hands out a page's address
  (`vm::object::PageBytes`), not a slice, and so does an mbuf that refers to a file's page
  (the eighth review; for a time `sendfile` sent a copy instead).
- **What a review is not:** the reviewers read; they did not run Miri or a model checker, and
  the largest files with few sites were read around each site, not from top to bottom (each
  group's notes said which; they are kept with the session's working files, not here).

## The check

`docs/unsafe-review.tsv` has one line per file: a digest of its `unsafe` code (every `unsafe`
block, function, implementation and `extern` block, and every `global_asm!`, without comments
and with white space folded), the number of such sites, the commit it was reviewed at, and by
whom. `cargo xtask unsafe-review` lists the files whose digest differs or that have no line or
no section here, and `cargo xtask check` fails on any (it is part of the policy check).

A change to a file's `unsafe` code therefore needs a review of that file again: read each
changed site against the invariants in its section, bring the section up to date, and record it:

```sh
cargo xtask unsafe-review                                   # what is stale
cargo xtask unsafe-review --record sys/vm/src/dma.rs --commit <commit> --by "<who>"
```

A change of comments or of safe code does not make a file stale.

## Architecture code (`arch/`)

### arch/aarch64/mem/src/lib.rs
- Sites: 36
- Invariants: the `mv` moves: each pointer aligned to its size and inside a range the caller may
  touch; `memcpy`/`memset`: the C contracts (readable source, writable destination, no overlap);
  the misaligned-source path reads whole aligned words that hold the range's first and last bytes
  (never crosses a page, done in assembly so not a Rust-level out-of-bounds read on the kernel
  target); loops are inline assembly so the compiler cannot turn them back into `memcpy` calls.
- Findings: none

### arch/aarch64/src/cache.rs
- Sites: 14
- Invariants: `CTR_EL0` read has no side effects; `DC CVAU/CVAC/CIVAC`, `IC IVAU/IALLU(IS)` and
  barriers change no memory contents.
- Findings:
  - COMMENT arch/aarch64/src/cache.rs:48 (also :67, :89, :106, :124): the SAFETY comments say only
    that contents do not change; they omit that the by-address operations take a translation fault
    on an unmapped address (fatal data abort in the kernel). The twin `cpu::flush_cache_range`
    (cpu.rs:62) is an `unsafe fn` for exactly this reason, while `sync_icache`, `prepare_code`,
    `clean_to_poc`, `invalidate_to_poc` are safe and take any `usize`. No memory unsafety (a
    panic), but state the "range is mapped" condition or make them agree.
    - Resolution: comment corrected.

### arch/aarch64/src/context.rs
- Sites: 2
- Invariants: `abyss_context_switch` saves and loads exactly the AAPCS64 callee-saved set plus sp
  at the `hal::Context` word offsets (13 of 16 words); soft-float kernel, so no FP registers live;
  a new context enters `abyss_thread_start` with x19 = entry, x20 = argument, x29 = 0, sp 16-byte
  aligned.
- Findings: none

### arch/aarch64/src/cpu.rs
- Sites: 30
- Invariants: system-register reads/writes without memory effects; `TPIDR_EL1` points at this
  CPU's `CpuLocal` (static for CPU 0, leaked `CpuBlock` for the others) from `init_*cpu` on, and
  only this CPU writes its block; `with_local` makes a `&mut CpuLocal` with IRQs masked;
  `SP_EL0` holds the running thread, which starts with a `hal::ThreadLocal` and outlives its run.
- Findings:
  - UNSOUND arch/aarch64/src/cpu.rs:416: `pub fn set_current_thread(t: *const ())` is safe, but
    `thread_local()` (cpu.rs:347-351) later dereferences that pointer as `&'static
    hal::ThreadLocal` in every `critical_enter`/`critical_exit`/`owe_preempt`, and the doc says
    "Interrupts must be masked". Any safe caller of `arch::cpu::set_current_thread` (the module is
    `pub`) can make the next `critical_enter` dereference an arbitrary pointer. The only caller
    today is the hal hook (lib.rs:278), reached through `hal::set_current_thread`, which is
    `unsafe`. Make the arch function `unsafe fn` with the hal's contract (or `pub(crate)`).
    - Resolution: fixed (`unsafe fn`, private to the crate; the hook calls it under the contract of `hal::set_current_thread`).
  - COMMENT arch/aarch64/src/cpu.rs:336: "with IRQs masked nothing else on this CPU touches it"
    leaves out FIQs: `with_local` masks only I (`daifset #2`), `enable_interrupts` unmasks I and F
    (`daifclr #3`), and trap.rs:164 sends FIQ slots 6/10 to the same `abyss_interrupt`, whose
    handler calls `interrupt_nest` -> `with_local` (a second `&mut CpuLocal`, and a torn
    read-modify-write). Latent only: every interrupt is configured Group 1 (IRQ), so no FIQ is
    expected at EL1. Mask `#3` in `with_local`, as `save_disable_interrupts` does.
    - Resolution: fixed (`with_local` masks both kinds, `daifset #3`).
  - COMMENT arch/aarch64/src/cpu.rs:219: "Written once by `init_boot_cpu`, on the boot CPU, before
    anything reads it" is not what happens: CPU 0's block is written for the kernel's whole life
    (`critical`, `owed`, `interrupts`, `thread`, `kernel`). The real discipline is "only the CPU
    whose `TPIDR_EL1` points at it touches it"; the `Racy` Sync comment (lib.rs:155, "in Phase 1
    all of them happen on the boot CPU with interrupts disabled") is stale in the same way.
    - Resolution: comment corrected.
  - COMMENT arch/aarch64/src/cpu.rs:502: the semihosting call returns its result in `x0`, which is
    declared `in("x0")` (compiler assumes it unchanged). Harmless while `SYS_EXIT_EXTENDED` never
    returns under QEMU; declare `inout("x0") 0x20u64 => _` so the "if it returns" case in the
    comment is true.
    - Resolution: comment corrected.

### arch/aarch64/src/crypto.rs
- Sites: 1
- Invariants: C-ABI assembly routines using only x0-x10 and v0-v7, v16-v19 (caller-saved);
  callers (sys/crypto) hold a kernel FP/SIMD section and pass round keys of `rounds + 1` blocks
  and whole 16-byte blocks. (`rounds` of 10/12/14 only: `rounds == 1` would make the round loop's
  counter wrap; not reachable from the key schedules.)
- Findings: none

### arch/aarch64/src/entry.rs
- Sites: 3
- Invariants: `_start`/`abyss_ap_start` run position-independent under an identity map or with
  the MMU off, interrupts masked, touching only scratch registers and x19-x23 until the stack is
  set; EL2 state is programmed before `eret` to EL1h; the jump to the linked address goes through
  a relocated `.quad` read after the MMU is on; `start` runs once on the boot CPU.
- Findings:
  - COMMENT arch/aarch64/src/entry.rs:15: "The MMU-off window makes no data accesses, so no cache
    maintenance is needed" is not true: `ldr x9, ={hcr}` (:98, EL2 MMU off), `={sctlr_res1}`
    (:141), `={mair}` (:162), `={tcr}` (:164), `={sctlr_on}` (:175) are literal-pool loads, and
    the AP path reads the `ApBoot` (:72-75) with caches off. They work because the loader cleans
    the image to the point of coherency (`cache::prepare_code`) and smp cleans the `ApBoot`
    (`clean_to_poc`); the comment should name that dependency instead of denying the accesses.
    - Resolution: comment corrected.

### arch/aarch64/src/fixup.rs
- Sites: 5
- Invariants: every `(fault, fixup)` pair the assembly emits lies between the linker's
  `__start_abyss_extable`/`__stop_abyss_extable`, 8-byte aligned and relocated by the loader;
  `abyss_probe_read_u64`'s one load is covered by an entry and returns `{value, faulted}` in
  x0/x1 (a 16-byte `repr(C)` aggregate).
- Findings:
  - COMMENT arch/aarch64/src/fixup.rs:73: `probe_read` is a safe `pub fn` that loads from any
    8-byte-aligned address; the SAFETY comment covers only unmapped addresses. A mapped device
    register is read too (read side effects; an external abort arrives as an SError, which no
    fixup covers). Its one caller, the backtrace walker, passes frame pointers; say so, or
    restrict the range to kernel RAM.
    - Resolution: fixed (`probe_read` is an `unsafe fn`, as on x86_64).

### arch/aarch64/src/fpu.rs
- Sites: 12
- Invariants: the save area is `area_size()` bytes, 16-byte aligned, laid out for the boot CPU's
  SVE vector length `VL`; the soft-float kernel never uses V/Z/P registers, so the blocks need no
  clobber lists as far as the compiler goes; `CPACR_EL1.ZEN` holds "this thread started SVE" and
  is saved/restored with the area.
- Findings:
  - BUG (latent: only on a machine whose CPUs differ in largest SVE vector length; none in hand)
    arch/aarch64/src/fpu.rs:53-58: every CPU sets `ZCR_EL1.LEN` to its own maximum, but `VL` (and
    so `area_size()` and the P-register base `area + 32 * VL`) is measured on the boot CPU only.
    On a CPU with a longer maximum, `save` (:280-306, `str zN, [.., #N, mul vl]` uses the live
    vector length) writes `32 * vl_cpu + ...` bytes into an area sized for the boot CPU's: a heap
    overrun on every switch-out there. Fix: on the other CPUs program `ZCR_EL1.LEN` (and
    `ZCR_EL2.LEN` in entry.rs:110) to `VL / 16 - 1` and check `rdvl` equals `VL`, or take the
    minimum over all CPUs before any area is allocated (FreeBSD's `sve_max_vector_len`).
    - Resolution: fixed (every CPU is set to the boot CPU's vector length through `ZCR_EL1` and checked; a CPU that cannot have it is a panic at its start, `kernel/src/threads.rs`).
  - COMMENT arch/aarch64/src/fpu.rs:305: `save` with SVE ends with `rdffr p0.b` and leaves the
    live `p0` holding FFR; it is not a read-only operation on the registers. Callers that save and
    keep running without a `restore` (sys/sched/src/fpu.rs `inherit` for fork, `read_state` for
    signal frames/getcontext; `simd_enter`'s comment says "saving only reads the registers")
    return to user mode with `p0` replaced by FFR. No kernel memory is at risk and the value is
    the thread's own; reload `p0` after storing FFR (`ldr p0, [{p}, #0, mul vl]`) or document that
    `save` clobbers `p0`.
    - Resolution: fixed (`p0` is loaded again after the first-fault register is stored).

### arch/aarch64/src/gic.rs
- Sites: 15
- Invariants: `GICD` holds the distributor window `init_distributor`'s caller mapped for good;
  a `gicr` argument maps a redistributor's two 64 KiB frames; register indices are bounds-checked
  by `regs` (`at` asserts `i < N`); CPU-interface system registers exist on a GICv3 system.
- Findings:
  - UNSOUND arch/aarch64/src/gic.rs:180, :269, :314: `find_redistributor(base, len, ..)`,
    `processor_number(gicr)` and `enable_private(gicr, ..)` are safe `pub fn`s that build an
    `Mmio` block from a caller-supplied address and read or write it ("SAFETY: the caller passes a
    mapped redistributor" puts an obligation on a safe function's caller). Any safe caller can
    read/write arbitrary kernel addresses at the register offsets. Make them `unsafe fn` like
    `init_cpu`/`enable_lpis`, or take a token type that only an `unsafe` constructor makes.
    - Resolution: fixed (the three are `unsafe fn`; the kernel's callers say where the regions were mapped).
  - UNSOUND arch/aarch64/src/gic.rs:92-95: `gicd()` assumes `init_distributor` ran; the safe
    `distributor_iidr`, `lpi_id_bits`, `configure_spi`, `route_spi`, `set_spi_enabled`,
    `enable_shared` called before it use base 0 (MMIO reads/writes at 0x4..0x7fe0, the user half:
    a fault with walks disabled or PAN, a write into the current process on a CPU without PAN).
    No present caller does. Assert the base is nonzero in `gicd()`.
    - Resolution: fixed (`gicd()` asserts the distributor base is set).

### arch/aarch64/src/lib.rs
- Sites: 48
- Invariants: the `abyss_*` hooks are defined once by `kernel_hooks!` with the signatures declared
  here (Rust ABI on both sides); the `abyss_hal_*` functions match `hal`'s `*Fn` types (checked by
  the `const _` lines) and pass the hal's contracts through; `Racy<T>` is `Sync` on the promise
  that each use documents its own discipline (one use: `cpu::CPU0`).
- Findings:
  - COMMENT arch/aarch64/src/lib.rs:155: see cpu.rs:219 above; the "Phase 1 ... boot CPU with
    interrupts disabled" justification no longer describes `CPU0`'s use, and the impl has no
    `T: Send` bound (harmless for the one private use).
    - Resolution: comment corrected.
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: `abyss_hal_load_debug` turns its pointer into a `&[u64; 65]` over the `DEBUG_WORDS` words the scheduler passes from a `[u64; 65]`; `abyss_hal_clear_debug` takes none. Both call the `user` functions under the hal's contract.

### arch/aarch64/src/mmu.rs
- Sites: 11
- Invariants: TTBR/TCR changes touch only the half the caller vouches is unused or correctly
  mapped; TLB invalidations and barriers change no memory; `with_tables` runs with interrupts
  disabled, restores TTBR0/TCR and `SP_EL0` (the running thread) after the firmware call.
- Findings: none

### arch/aarch64/src/smp.rs
- Sites: 7
- Invariants: `ap_start` gets a live `ApStart` and a leaked `CpuBlock` dedicated to this CPU, at
  kernel addresses with interrupts masked; PSCI calls follow SMCCC with the function's effects
  vouched for by the caller.
- Findings:
  - BUG (latent: only on SMCCC 1.0 firmware; 1.1 and later preserve x4-x17, as QEMU and the
    Orange Pi's firmware do) arch/aarch64/src/smp.rs:91-106: the `smc #0` / `hvc #0` blocks
    declare only x0-x3 as clobbered. SMCCC 1.0 lets the callee change x4-x17, and the compiler
    may keep live values there across the inline call (FreeBSD and Linux make the call from an
    out-of-line function, where those registers are caller-saved anyway). Add
    `lateout("x4") _ ..= lateout("x17") _` (or `clobber_abi("C")`).
    - Resolution: fixed (`psci_call` declares `x4` to `x17` clobbered).
  - UNSOUND arch/aarch64/src/smp.rs:115: `psci_cpu_on` is a safe `pub fn` that starts a CPU
    executing at a caller-supplied physical `entry` with a caller-supplied `context` ("CPU_ON
    only starts another CPU" does not cover where it starts). A safe caller can start a CPU in
    arbitrary memory. The one caller passes `abyss_ap_start` and a cleaned `ApBoot`; make it
    `unsafe fn` with that contract.
    - Resolution: fixed (`unsafe fn` with the start-up contract).

### arch/aarch64/src/timer.rs
- Sites: 4
- Invariants: reads of the virtual counter and writes to this CPU's own virtual timer; no memory
  effects.
- Findings: none

### arch/aarch64/src/trap.rs
- Sites: 10
- Invariants: the vectors run on `SP_EL1` with interrupts masked, save a whole 304-byte
  `TrapFrame` (16-byte multiple) and restore it on exit; entries from EL0 swap `SP_EL0` (user sp
  <-> running thread from the `TPIDR_EL1` block); `dispatch` and every hook return with
  interrupts masked (checked: `mm::space::page_fault` re-masks before returning), so nothing
  clobbers `ELR_EL1`/`SPSR_EL1` between their restore and `eret`; `frame.spsr` reaching the exit
  path from user-supplied contexts is filtered by the kernel (checked: `signal::prepare_context`
  rejects M and AArch32 bits and DAIF changes; ptrace takes only `PSR_SETTABLE_64`).
- Findings:
  - COMMENT arch/aarch64/src/trap.rs:48: the entry stores to `[sp]` with no check that `SP_EL1` is
    valid. A kernel stack overflow into a guard page faults again inside the vector, each nested
    entry moving sp down another 304 bytes until it leaves the guard and a frame is written over
    whatever lies below, before the fatal trap is reported. Nothing states this limit; an
    overflow check (or a per-CPU emergency stack, as for x86_64's double fault) would turn it
    into a clean panic.
    - Resolution: comment corrected.

### arch/aarch64/src/user.rs
- Sites: 41
- Invariants: user memory is touched only by `LDTR`/`STTR` (EL0 permissions, so a kernel address
  faults; every user page has AP[1] set) and, for compare-and-swap, by exclusives on a range the
  caller checked below `USER_END` with PAN lifted and put back on every exit, the fault exit
  included; each such instruction has an `abyss_extable` entry whose fixup uses no stack and
  returns through x30; `enter_user` jumps to the common exit path with sp at the frame and
  interrupts masked; system-register writes (CNTKCTL, SCTLR.MSCEn/SPAN, TCR.E0PD1, MDSCR.SS,
  TPIDR_EL0, TTBR0) change only EL0's view.
- Findings:
  - COMMENT arch/aarch64/src/user.rs:247-252: `enter_user`'s contract does not say the frame must
    be 16-byte aligned. `mov sp, {frame}` then `ldp ..., [sp, #256]` runs with `SCTLR_EL1.SA` set,
    and `SP_EL1` stays at `frame + 304` for every later exception; `TrapFrame` is `repr(C)` of
    `u64`s (alignment 8), and the one caller (kernel/src/proc.rs:3199) passes a stack local, which
    is 16-aligned only by the compiler's layout. A frame at 8 mod 16 is an SP alignment fault in
    the kernel (a crash, not memory unsafety). Give `TrapFrame` `#[repr(C, align(16))]` or state
    the requirement.
    - Resolution: comment corrected.

FILES: 15 reviewed of 15 with unsafe
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: `write_debug_reg` writes `DBGB{V,C}R<n>_EL1` and `DBGW{V,C}R<n>_EL1`, only for `n` below the counts `ID_AA64DFR0_EL1` gives (the loop bounds), and only with `MDSCR_EL1.MDE` clear (`load_debug` turns it off first and on again, last, when a control register has its enable bit set); an out of range pair is ignored by the match. The control registers' fields were validated by `set_dbregs` (EL0 only, unlinked, no kernel addresses), and `KDE` stays clear, so EL1 takes no debug exceptions. `set_mde` is a read-modify-write of `MDSCR_EL1` that leaves the software step bit and the rest, with interrupts masked, so it cannot interleave with `sync_step`. The OS lock is open (`init_cpu`).
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo), after Fable 5.2's review: `init_cpu` clears `MDSCR_EL1.KDE` (a read-modify-write of one bit, interrupts not yet relevant at boot) so firmware cannot leave kernel debug on.

### arch/hal/src/lib.rs
- Sites: 64
- Invariants:
  - `extern "Rust"`/`extern "C"` hooks: the one linked arch crate defines each symbol with the
    declared signature (the arch crates check theirs against the `*Fn` types).
  - `switch`, `set_cpu_local`, `set_current_thread`, `fpu::*`, `crypto::*`, `user::*`: the
    caller's contract is passed straight through to the arch routine.
  - `critical::exit`: `HANDLER` only ever holds a `fn()` (`set_preempt_handler`).
  - arm64 LSE atomics: `LSE` is true only when every CPU has FEAT_LSE; barriers and `yield`
    have no memory effects.
- Findings:
  - COMMENT arch/hal/src/lib.rs:200: `atomic::cpu_has_lse` is a safe `pub fn`, and the SAFETY
    comments at 224, 250 and 274 ("every CPU has the instruction") rest on it being called
    truthfully; a wrong call gives an undefined-instruction trap in every contended lock, not
    memory unsafety. Say so at the setter (or make it `unsafe`/`pub(crate)`-like, arch only).
    - Resolution: comment corrected.
  - COMMENT arch/hal/src/lib.rs:894 (also 352): `irq::enable` and `wait_for_interrupt` are safe
    but open the interrupt window; every "interrupts masked while the reference lives" argument
    elsewhere (per-CPU data, `set_kernel_stack`, `switch`) depends on no safe code calling them
    inside such a region. The dependence is not written down anywhere in the crate.
    - Resolution: comment corrected.
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: `user::load_debug` and `clear_debug` forward to the arch crate's `abyss_hal_load_debug` and `abyss_hal_clear_debug`, declared with the arch crates' signatures (a pointer to `DEBUG_WORDS` words, which a `&[u64; DEBUG_WORDS]` guarantees; nothing). Their contract, interrupts masked and a state the kernel validated, is the callers'; the only callers are the scheduler's switch-in and `set_current_debug`. Nothing is called off the target (`#[cfg(target_os = "none")]`).

### arch/x86_64/mem/src/lib.rs
- Sites: 32
- Invariants:
  - `memcpy`/`memmove`/`memset`/`memcmp`/`bcmp`: the C contracts (`n` readable/writable bytes);
    every load and store, the overlapping head and tail words included, lies inside `[p, p+n)`.
  - `forward`/`backward`: each word is read before anything that could overlap it is written;
    `rep movsb`/`rep stosb` rely on DF clear (the ABI; trap and syscall entry do `cld`).
- Findings: none

### arch/x86_64/src/apic.rs
- Sites: 18
- Invariants:
  - x2APIC MSRs exist once `init_cpu` enabled the mode on this CPU; in xAPIC mode `XAPIC_BASE`
    is the uncached window `init` was given, mapped for good.
  - `IoApic`: the window from `IoApic::new` is exclusively this object's; the index/data pair
    is not atomic, so callers serialize (the kernel keeps them in a `SpinLock`).
  - `icr_gap`: `HOOK` only holds a `fn()`.
- Findings:
  - UNSOUND arch/x86_64/src/apic.rs:197: `send_init` and `send_startup` (203) are safe `pub fn`s:
    safe code can reset any CPU or start one executing an arbitrary real-mode page. Present
    callers (kernel `smp.rs`) are right. Make both `unsafe` with the start-up contract.
    - Resolution: fixed (both are `unsafe fn` with the start-up contract).
  - UNSOUND arch/x86_64/src/apic.rs:109: `read`/`write` (123) dereference `XAPIC_BASE + reg`
    with no check that it was set: the safe `pub fn`s (`eoi`, `id`, `send_ipi`, `set_deadline`,
    ...) called before `init`, or after `init(None)` on a CPU without x2APIC (`unwrap_or(0)` at
    98), write to addresses 0x20..0x3e0. The kernel passes `Some` exactly when x2APIC is
    missing, so no present caller does it. Have `init` refuse `None` without x2APIC (panic), and
    state in its contract that `None` is only valid with x2APIC.
    - Resolution: fixed (`init` asserts a nonzero xAPIC window when the CPU has no x2APIC; its contract says `None` is for x2APIC only and that nothing here runs before it).

### arch/x86_64/src/context.rs
- Sites: 2
- Invariants:
  - `abyss_context_switch`: `hal::switch`'s contract (interrupts masked, `to` saved by it or
    built by `init`, its stack mapped and unused elsewhere); only callee-saved registers, `rsp`
    and the resume address are kept (RFLAGS is not).
  - `abyss_thread_start`: `init` puts a 16-byte-aligned stack top in word 6, so the entry
    function is called with the ABI's alignment.
- Findings: none

### arch/x86_64/src/cpu.rs
- Sites: 44
- Invariants:
  - `rdmsr`/`wrmsr`/`set_cr0`/`set_cr4`/port I/O: `unsafe fn`s that pass the caller's contract
    to one instruction; register reads (`cr0`..`cr4`, `rdtsc`, `rbp`, flags) have no effects.
  - `wait_for_interrupt`: MONITOR/MWAIT used only after `mwait_usable`; the monitored line is a
    static.
  - `flush_cache_range`: the caller's range is mapped; `prefetchw`/`clflush`/fences change no
    data.
- Findings:
  - UNSOUND arch/x86_64/src/cpu.rs:423: `PortBlock::read`/`write` (429) take any `n` and access
    port `base + n` (wrapping in release builds); the constructor's contract only covers "the
    ports in the block", whose size the type does not know. Safe code holding a `PortBlock` can
    reach any I/O port. Give the block a length and check `n`, or make the accessors `unsafe`.
    - Resolution: fixed (the block has a length, and every access checks the register number against it, with `checked_add` on the port).
  - COMMENT arch/x86_64/src/cpu.rs:484: `crc32c_sse42` is a safe `pub fn` whose SAFETY comment
    (489) is "the caller checked the CPU has it"; a safe function cannot put that on its caller.
    The one caller (kernel `fs/ufs.rs:493`) checks `has_sse42`. Make it `unsafe`, or check
    inside. Likewise `enable_interrupts` (177) and `wait_for_interrupt` (281, 306): "the caller
    is ready for interrupts" on safe functions.
    - Resolution: comment corrected.
  - COMMENT arch/x86_64/src/cpu.rs:449: `hardware_random` reads CPUID leaf 7 without checking
    the maximum basic leaf (CPUID returns the highest leaf's data for one out of range), so the
    SAFETY comment "the CPU has RDSEED" is not established on a CPU whose maximum leaf is below
    7. `#UD`, not memory unsafety.
    - Resolution: comment corrected.

### arch/x86_64/src/crypto.rs
- Sites: 1
- Invariants:
  - The routines follow the System V convention with pointer and integer arguments only and
    clobber only caller-saved registers (rax, r9, r10, xmm0-15); bounds are the `hal::crypto`
    contracts (`16 * (rounds + 1)` key bytes, `16 * blocks` data bytes, 16-byte iv/ctr/y/h);
    the caller holds a kernel FP/SIMD section and checked `available`.
- Findings: none

### arch/x86_64/src/entry.rs
- Sites: 3
- Invariants:
  - `_start`: the loader's contract (`rdi` BootInfo, `rsi` tables that map the kernel at its
    linked address and identity-map RAM); runs once on the boot CPU with interrupts off.
  - `start`: GDT/TSS/GS, then the IDT, before anything uses them.
- Findings:
  - BUG arch/x86_64/src/entry.rs:55: the stack is misaligned for everything that runs on the
    boot stack. `__boot_stack_top` is 16-byte aligned (kernel.ld:77); `push rbp` then `call`
    enters `start` with `rsp % 16 == 0`, where the System V ABI has `rsp % 16 == 8` at function
    entry (compare `context::init`, which gets it right). The compiler places 16-byte-aligned
    locals (`u128`, `hal::Context`, any `repr(align(16))`) assuming the ABI, so they sit at
    addresses 8 off: misaligned references (undefined behaviour) in `kmain` and all it calls on
    that stack. It has no visible effect today only because the kernel is soft-float (no
    `movaps`). The same at arch/x86_64/src/smp.rs:118 for every AP (the stack top the kernel
    passes is page aligned and becomes the idle thread's stack for good). Fix: push two words
    (`push rbp` twice, or `sub rsp, 8` first) before the `call` in both places.
    - Resolution: fixed (the `push` before the call is gone).

### arch/x86_64/src/fixup.rs
- Sites: 10
- Invariants:
  - `abyss_extable`: the linker puts every `(fault, fixup)` pair between
    `__start_abyss_extable` and `__stop_abyss_extable`; `lookup` reads only that range.
  - `probe_read`, `rdmsr_safe`, `wrmsr_safe`: the one instruction that may fault has a table
    entry; a fixup leaves the stack as it was (leaf routines).
- Findings:
  - UNSOUND arch/x86_64/src/fixup.rs:111: `probe_read` is a safe `pub fn` that loads 8 bytes
    from any aligned address: a device register with read side effects, or (on a CPU without
    SMAP) user memory outside the copy routines. Callers are the backtrace walker and tests.
    Document the limit or make it `unsafe`. (See also the NMI finding in trap.rs: its deliberate
    faults are what lets NMIs nest.)
    - Resolution: fixed (`probe_read` is an `unsafe fn`, and so is `backtrace::walk`, which reads no user address; `walk_within` keeps the walk of another thread's stack inside that stack).

### arch/x86_64/src/fpu.rs
- Sites: 14
- Invariants:
  - `init_area`/`save`/`restore`: `area` is `area_size()` bytes, 64-byte aligned; CR0.TS is
    clear; a restored image is one `save`/`init_area` made or one the kernel checked as XRSTOR
    does (`signal::fpu_image`).
  - `XCR0`/`AREA_SIZE` are written by the boot CPU before any other CPU or thread reads them.
- Findings:
  - COMMENT arch/x86_64/src/fpu.rs:168: `load_call_store`'s `asm!` blocks write xmm/ymm0-15
    without declaring them clobbered and expect the values to survive between blocks. It holds
    only because the kernel target is soft-float; the SAFETY comment says that of `between` but
    not of the blocks themselves. Self-test only.
    - Resolution: comment corrected.

### arch/x86_64/src/gdt.rs
- Sites: 18
- Invariants:
  - `load`: the block is `'static` and this CPU's alone; from then on `GS` base is its
    `CpuLocal`, and every `gs:[off]` access matches the `offset_of!` assertions.
  - Per-CPU counters change in one instruction (no interrupt or migration between finding the
    block and updating it); `set_kernel_stack` runs with interrupts masked (the switch path).
  - The whole scheme assumes kernel code always runs with the kernel's GS base: see trap.rs.
  - The three IST stacks (16 KiB each) are inside `CpuBlock` with no guard pages: an overflow
    runs into the next stack down, then the TSS, GDT and `CpuLocal`.
- Findings:
  - COMMENT arch/x86_64/src/gdt.rs:227: `cpu_id` (and the other `gs:` readers) are safe and
    valid only after `load` on this CPU; before it they read through whatever GS base the
    firmware left. Nothing calls them earlier (`start` loads the GDT first). The comment says
    "from `load` on" but nothing enforces it.
    - Resolution: comment corrected.
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo), after Fable 5.2's independent review of 76269554: a fourth interrupt stack (`IST_DEBUG`) per CPU, set up as the other three are (top word holds the kernel GS base). Found by Fable's independent review of the hardware breakpoint commit: a `mov ss` before a `syscall` delivers a pending debug exception at the entry point in kernel mode on the user's stack pointer, so the exception needs a stack of its own.

### arch/x86_64/src/lib.rs
- Sites: 49
- Invariants:
  - `kernel_hooks!` and the `extern "Rust"` block: the kernel binary defines each hook once
    with the declared signature; the `hal_hooks` definitions are checked against `hal::*Fn`.
  - `Racy<T>`: `Sync` for any `T`; each use (`CPU0`, `IDT`) is written once on the boot CPU
    before interrupts or other CPUs and read-only after. It is `pub(crate)`, so the unbounded
    impl cannot leak.
- Findings: none
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: `abyss_hal_load_debug` turns its pointer into a `&[u64; 6]` over the first six of `DEBUG_WORDS` (65) words it was given from a `[u64; 65]`: in bounds and aligned. `abyss_hal_clear_debug` has no input. Both call `user::load_debug`/`clear_debug` under the hal's contract.

### arch/x86_64/src/mmu.rs
- Sites: 7
- Invariants:
  - `install_kernel_tables`, `with_tables`: the caller's root maps the running code, stack and
    data at the same addresses; TLB flushes (`invlpg`, CR4.PGE toggle) change no mapping.
- Findings: none

### arch/x86_64/src/smp.rs
- Sites: 4
- Invariants:
  - The trampoline blob and its patch offsets are bounded by symbols in one read-only section.
  - `ap_start`: the kernel leaked `ApStart` and its `CpuBlock` for this CPU alone; it runs once
    with interrupts masked.
- Findings:
  - BUG arch/x86_64/src/smp.rs:118: stack misaligned by 8 at `call ap_start`, as in
    entry.rs:55 (described there).
    - Resolution: fixed (the same).

### arch/x86_64/src/trap.rs
- Sites: 17
- Invariants:
  - Entry stubs and `TrapFrame` share one layout; `dispatch`/`syscall_dispatch` get `rsp` as
    the frame with the stack 16-byte aligned (22 words pushed).
  - GS: traps swap by the saved CS's privilege; NMI, double fault and machine check (IST
    stacks) decide by the sign of `IA32_GS_BASE`, on the assumption that a user GS base is
    never an upper-half address.
  - `syscall` entry: interrupts masked by SFMASK across `swapgs` and the stack switch;
    `sysretq` only for an untouched frame with user CS/SS and `rip < USER_END`.
  - `IDT` is written once on the boot CPU; `NM_HANDLER` only holds a `fn() -> bool`.
- Findings:
  - BUG arch/x86_64/src/trap.rs:83: the paranoid entry's test (`js 1f`: GS base negative means
    "already the kernel's") is defeated by user mode. `user::init_cpu` sets CR4.FSGSBASE
    (user.rs:57), so any process can run `wrgsbase` with a canonical upper-half value (the
    `USER_END` check in `sysarch(AMD64_SET_GSBASE)` does not apply to the instruction; the value
    stays loaded while the thread runs). An NMI (bhyve/QEMU `nmi`, a hardware NMI) or a
    machine check that arrives while that thread is in user mode, or in the `swapgs` windows of
    `syscall` entry/exit and `user::tls2`/`set_tls2`, then runs the handler without swapping:
    `hal::cpu_id`, `current_thread`, the critical-section `inc`/`dec dword gs:[32]` and
    everything `panic::nmi` calls read and write through a user-chosen kernel address. The same
    assumption is in the fatal path at 428. Fix as FreeBSD does (amd64 `exception.S`, NMI and
    MC entry): keep this CPU's `CpuLocal` pointer at the top of each IST stack, and on entry
    compare `IA32_GS_BASE` with it, writing it (and restoring the old value on exit) when they
    differ; take CS's privilege into account for the user-mode case.
    - Resolution: fixed (the entry compares the GS base with the per-CPU pointer stored above its stack, as FreeBSD's `nmi_stack`; `gdt.rs` stores it). Test: `nmis_are_taken_and_returned_from`.
  - BUG arch/x86_64/src/trap.rs:145: `iretq` to user mode can fault in kernel mode with the
    user's GS live, and nothing recovers. A frame's `rip` is not checked anywhere on the trap
    exit path: `sigreturn`/`setcontext` copy `mc_rip` unchecked (kernel
    `signal/x86_64.rs:257`), and a `syscall` instruction in the last two bytes of the top user
    page (mappable: the map's range ends at `USER_END`) saves `rcx = 0x0000_8000_0000_0000`;
    `syscall_dispatch` (449) rightly refuses `sysretq` for it and sends it to `iretq`. On Intel
    CPUs `iretq` with a non-canonical `rip` raises #GP at the `iretq` itself, at CPL 0, after
    the `swapgs` at 143: the handler runs on the user's GS base, finds no fixup, and ends in
    `abyss_fatal_trap`: an unprivileged kernel panic. With an upper-half user GS base (the
    finding above) the check at 428 does not swap back either, and the panic path runs on the
    attacker's GS. Fix: a fixup for the `iretq` (FreeBSD's `doreti_iret_fault`: swap GS back
    and turn the fault into the thread's own user-mode trap, i.e. a signal), and/or refuse a
    non-canonical `rip` when a frame is rewritten and end the user map one page lower (FreeBSD's
    `VM_MAXUSER_ADDRESS` leaves the top page out for this reason).
    - Resolution: fixed (a fault at `abyss_iretq` with a user frame under it swaps GS and becomes the user's fault, as FreeBSD's `doreti_iret_fault`). Test: `tests/user/badrip.c`.
  - BUG arch/x86_64/src/trap.rs:90: NMIs can nest and overwrite the live NMI frame. The NMI
    handler (`panic::nmi`) walks the interrupted frame-pointer chain with `probe_read`, whose
    deliberate page faults return with `iretq`, which unblocks NMIs; so does any other fault in
    the handler. A second NMI before the first handler finishes (it prints a report over the
    console, which takes long) starts again at the top of the same IST stack, over the first
    one's saved frame and locals; the first then returns through garbage. An NMI taken at
    `abyss_syscall_entry` walks a user-controlled `rbp`, so the fault is easy to arrange; the
    second NMI needs the operator or hardware. (`PRINTING`'s comment in kernel `panic.rs:106`,
    "they do not nest", relies on this.) Fix: no faulting accesses in NMI context (walk with a
    table lookup instead of a faulting probe), or the usual nested-NMI guard (detect re-entry
    by the saved `rsp` lying in the NMI stack and defer).
    - Resolution: fixed (`gdt::nmi_enter` moves the interrupt stack pointer for the handler's time; a nested one is dropped).
  - UNSOUND arch/x86_64/src/trap.rs:114: trap entry clears DF (`cld`) but not AC. A page fault
    or interrupt taken inside the copy routines' `stac`...`clac` window (user.rs:434, 598) runs
    its whole handler with SMAP off, and because `abyss_context_switch` does not carry RFLAGS,
    a handler that sleeps (a fault that pages in) hands AC=1 to the next thread until that one
    next returns through `iretq`/`sysretq`. No memory unsafety by itself: SMAP is silently not
    in force for unrelated kernel code. FreeBSD clears `PSL_AC` with `PSL_D` on every kernel
    entry (`exception.S`, `alltraps`: `andq $~(PSL_D | PSL_AC),(%rsp); popfq`). Add `clac`
    (when the CPU has SMAP) next to the `cld` at 114; `syscall` entry is covered by SFMASK.
    - Resolution: fixed (already in the tree with the lead's changes: trap entry runs `clac` after `cld` when the CPU has SMAP; nothing more changed here).
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo), after Fable 5.2's independent review of 76269554: vector 1 now enters through `abyss_trap_debug` on the IST stack: from kernel mode it joins the paranoid path (the live GS base is compared with the kernel's, the swap recorded in the error slot, undone at exit by the vector 1 test before the common `swapgs`); from user mode it swaps GS, copies the seven words the CPU and stub pushed onto the thread's kernel stack (rax parked below the frame while it moves, interrupts masked so nothing else uses the scratch slot) and continues as any user trap. The kernel-mode ignore of a user-address hit also requires `DR7` to have an enabled breakpoint (`debug_armed`).

### arch/x86_64/src/user.rs
- Sites: 53
- Invariants:
  - `abyss_user_copy*`, `abyss_user_*32/64*`: every instruction that touches memory has an
    `abyss_extable` entry whose fixup closes the SMAP window and returns "faulted"; they are
    leaf routines using only caller-saved registers; the caller checked the user range lies
    below `USER_END` and vouches for the kernel side. They are linked into `.abyss_usercopy`,
    on pages of their own (`kernel.ld`; P11.7): where they lie matters to speed, not to safety.
  - `init_cpu`: SMEP/SMAP/FSGSBASE only where CPUID has them; STAR/LSTAR/SFMASK match the GDT
    and `abyss_syscall_entry`.
  - `tls2`/`set_tls2`: interrupts masked across `swapgs`...`swapgs`; an NMI in between relies
    on the paranoid entry (see trap.rs).
  - `enter_user`: the frame is a user frame (CS/SS user, vector not 2, 8 or 18, which the exit
    path treats as "paranoid"); `sigcode`/`test_program` slices are bounded by symbols in
    read-only data.
- Findings:
  - COMMENT arch/x86_64/src/user.rs:155: `set_tls2`'s contract ("`v` must be canonical") is
    weaker than what the trap code assumes (a lower-half value: the paranoid entry tells the
    two GS bases apart by sign). Callers do pass values below `USER_END`; the contract should
    say so. With FSGSBASE on (57) user mode sets the base itself, which is the trap.rs:83 bug.
    - Resolution: comment corrected.
  - COMMENT arch/x86_64/src/user.rs:259: `enter_user`'s contract ("`frame` makes sense") does
    not name the two conditions the shared exit path needs: `frame.cs`/`ss` are the user
    selectors, and `frame.vector` is not 2, 8 or 18 (those skip the `swapgs`, entering user
    mode on the kernel's GS). The one caller (kernel `proc.rs:3199`) passes a new thread's
    frame (a copy of a `syscall` frame, or one from `user_frame`), and nothing copies a
    vector from user input, so it holds today.
    - Resolution: comment corrected.

FILES: 15 reviewed of 15 with unsafe
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: `load_debug` writes `DR7` zero first, then `DR0` to `DR3` and `DR6`, then `DR7`, so no breakpoint is armed while an address changes; it relies on the kernel having rejected what faults or traps the kernel: upper halves of `DR6`/`DR7` set (a `#GP` on write), general detect (bit 13, which traps the next debug register access, this one), I/O breakpoints, and enabled addresses at or above the user space limit (`set_dbregs` in `kernel/src/ptrace.rs`). `take_dr6` reads and zeroes `DR6` in the `#DB` handler. All with interrupts masked, as the scheduler calls them. No memory is touched (`nomem`).
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo), after Fable 5.2's independent review of 76269554: `debug_armed` reads `DR7` (no effect). Also found by Fable's review: the debugger's `DR6` is now masked to the four hit bits in `set_dbregs`, so a stale single-step bit or hit bit cannot misclassify a later trap.

## The scheduler and locks (`sys/sched`)

### sys/sched/src/context.rs
- Sites: 2
- Invariants: `Sleepable::assume` and `IrqCx::assume` are unsafe constructors whose callers vouch
  for the context; the tokens are neither `Send` nor `Sync`.
- Findings: none

### sys/sched/src/fpu.rs
- Sites: 23
- Invariants: a thread's save area is `hal::fpu::area_size()` bytes at `hal::fpu::ALIGN`, written
  by the CPU switching it out and read by the one switching it in (ordered by `on_cpu`). State
  changes happen on the thread's own CPU with interrupts masked (kernel SIMD sections: preemption
  off). `LIVE` means CR0.TS is clear and the registers are the thread's.
- Findings:
  - BUG sys/sched/src/fpu.rs:148: `device_not_available` passes `initial()` to
    `hal::fpu::restore` without a null check. `initial()` returns null when its allocation fails,
    and `FpuArea::new` (thread.rs:300) ignores that, so a thread can exist with no initial image.
    Scenario (amd64, out of memory): the first FP/SIMD thread is created while the allocation of
    the image fails; it (or any thread after `fpu_drop`/exec) takes #NM in state `INIT`; the
    retry in the handler fails too; `restore(null)` loads from address 0. In the same state
    `read_state` (line 194) leaves `dst` unwritten, so its caller uses an uninitialised save area.
    Fix: make `FpuArea::new` return `None` when `fpu::initial()` is null, so every thread with an
    area has the image.
    - Resolution: fixed (`FpuArea::new` fails while there is no first image, so no thread has an area to fill from a null pointer).
  - UNSOUND sys/sched/src/thread.rs:641 / sys/sched/src/fpu.rs:265: `Thread::fpu_area` is a safe
    `pub fn` that calls `materialize`, which copies the initial image into the target's area and
    stores `AREA` for a thread that is not the caller, without checking that it is off CPU. For a
    thread running on another CPU this races with that CPU's #NM handler (state ends `AREA` while
    the registers are live, so the next switch out does not save them) and with `switch_out`'s
    save into the same bytes. The only callers (kernel/src/ptrace.rs) pass stopped threads. Make
    it `unsafe fn` with "the thread is off CPU and stays off", as `user_tls` has.
    - Resolution: fixed (`Thread::fpu_area` and `fpu::materialize` are `unsafe fn`).

### sys/sched/src/lib.rs
- Sites: 25
- Invariants: per-CPU blocks are leaked and never freed; their `Cell`s are touched only by the
  owning CPU with interrupts masked. `PerCpu::current` owns one strong reference to the running
  thread. A thread's `context`, `tls`, `space` are written by the thread itself or the CPU
  switching it out, and read by the CPU switching it in after `on_cpu` clears. The outgoing
  thread stays alive across `hal::switch` through a queue or `prev_owned`.
- Findings:
  - UNSOUND sys/sched/src/lib.rs:576: `current()` returns `&'static Thread`, but a thread is
    freed once it has exited and the last `Arc` is dropped (the reaper). `Thread` is `Sync`, so
    safe code can send the reference to another thread (`let t = sched::current();
    spawn(move |_| t.name())`) and use it after the first thread is freed. The SAFETY comment
    ("cannot be freed under itself") covers only uses by the running thread. Returning a
    non-`Send` borrow (or documenting the function as valid only on the calling thread and
    keeping `current_thread()` for anything stored) would close it.
    - Resolution: fixed (`current()` returns a `Current`, neither `Send` nor `Sync`, whose `&Thread` lives no longer than the value).
  - UNSOUND sys/sched/src/lib.rs:1514: `with_owner` (and `with_address_space`, line 1522) lend a
    borrow of the cell to a caller's closure under a documentation-only rule ("`f` must not call
    `set_owner`"); a closure that does drops the `Arc` the borrow points into (use after free
    from safe code). `set_owner` (line 1492) also does not mask interrupts, while
    kernel/src/statclock.rs:159 reads the cell from the statistics interrupt; today that read
    happens only for ticks that interrupted user mode, so it never lands inside `set_owner`'s
    two-word write, but the SAFETY comments ("only the current thread writes it, and that is us")
    do not state that condition. Fix: mask interrupts in `set_owner` around the replace (as
    `set_address_space` does) and make the `with_*` functions `unsafe` or guard against re-entry.
    - Resolution: fixed (`set_owner` masks interrupts around the replace; `set_owner`, `with_owner` and `with_address_space` are `unsafe fn`).
  - UNSOUND sys/sched/src/lib.rs:1107: `slice_deadline` (and `tick`, line 1122, `init_cpu`,
    `run_idle`) are safe `pub fn`s whose soundness needs "interrupts must be masked", which is
    only documented: called with interrupts on, the thread can migrate after `this_cpu()`, and
    `&*c.current.get()` then reads another CPU's `current` while that CPU switches and may free
    it. The one outside caller (kernel/src/time.rs:445) is on the timer interrupt path. Make them
    `unsafe fn` or assert the interrupt state.
    - Resolution: fixed (the four are `unsafe fn`).
  - COMMENT sys/sched/src/lib.rs:393: the `Sync` comment for `PerCpu` says other CPUs use only
    `runq` and `need_resched`; they also read and write `current_prio`, `capacity`, `smt` and
    `halted` (all atomics, so the impl is right), and `fpu::simd_enter`/`simd_leave` touch
    `fpu_ts` with preemption off, not interrupts masked (right, because no interrupt handler
    touches it while the critical section holds off switches).
    - Resolution: comment corrected.
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: `load_space` reads the thread's `debug` as it is switched in (the thread is about to run here, interrupts masked, so only a writer that waits for it to be off CPU could race, and none runs), loads it, or clears the CPU if the CPU's last thread's was loaded and this thread has none (`debug_loaded`, per CPU, written only here and in `set_current_debug` with interrupts masked). `set_current_debug` and `current_debug` touch the running thread's own cell with interrupts masked. A kernel thread keeps what the CPU has, as for `tls`: the next user thread loads or clears.
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo), after Fable 5.2's review: `set_current_debug` returns the old state instead of dropping it, so the free happens with interrupts enabled (as `set_address_space` does). Also, the data-race argument for `debug` is the `on_cpu` handoff: `while_asleep` needs `!on_cpu` under the thread's lock and the switch-in takes that lock before `load_space` runs.

### sys/sched/src/list.rs
- Sites: 9
- Invariants: a thread is on at most one list; its `Link` is touched only under that list's
  owner lock; the list owns one strong reference per thread (`Arc::into_raw`/`from_raw` paired in
  `push_back`/`unlink`).
- Findings: none
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo): `push_back`'s "already on a list" assertion became a panic that names the thread and reports its state (`try_lock`, so it cannot deadlock), `on_cpu` and the list length; no other change to the list code.

### sys/sched/src/lock/contention.rs
- Sites: 1
- Invariants: slot pointers are only ever stored from `&'static LockClass`.
- Findings: none

### sys/sched/src/lock/mutex.rs
- Sites: 12
- Invariants: the guard proves the owner word names the running thread, which gives exclusive
  access to the value. With the contested bit set under the waiter lock, the owner cannot release
  (its unlock needs that lock), so it is alive. Mutexes on a thread's contested list are held by
  it, so alive.
- Findings:
  - BUG sys/sched/src/lock/mutex.rs:99: `lock_slow` dereferences the owner read from the lock
    word (`(*owner).on_cpu`) with nothing keeping that thread alive. The spinner is preemptible
    and takes interrupts, so between the load at line 86 and the dereference the owner can
    unlock, exit, be reaped (`reap()` runs on every thread start) and have its `Thread` freed,
    if no one else holds its `Arc`. The read is then of freed, possibly reused, heap memory. The
    SAFETY comment's reason ("freed only after the reaper has seen them off every CPU") does not
    cover a spinner, which is registered nowhere. FreeBSD can do this read because thread
    structures are type-stable (never returned to the allocator). Fix: keep `Thread` memory
    type-stable (a never-freed slab for threads), or do the read inside a section the reaper
    waits for (preemption off plus an epoch/quiescent wait before the free). Same defect at
    sys/sched/src/lock/rw.rs:124.
    - Resolution: fixed (the owner is read inside a section of the `OWNERS` epoch; `Thread`'s `Drop` waits for every such section).
  - BUG sys/sched/src/lock/mutex.rs:249: `propagate` follows the chain past its first thread
    without holding anything that pins it. After `th.inner` is dropped (line 244), the mutex
    `next` that `th` was blocked on can be released (its `unlock_slow` needs only that mutex's
    waiter lock and `th`'s lock, neither held here), so (a) `(*next).owner_thread()` can read a
    mutex that `th` has since acquired, released and freed, and (b) the owner it names can have
    released and exited before `&*t` on the next iteration (line 237). The SAFETY comments
    ("owners in the chain are blocked and cannot exit", "a mutex outlives the threads blocked on
    it") hold only at the instant `blocked_on` was read. The window is short (interrupts are
    masked here), so it needs a stalled CPU (a hypervisor descheduling the vCPU, an SMI) to hit,
    but nothing excludes it. Fix as above (type-stable threads cover (b)); for (a) read the
    owner while still holding `th.inner`, which `unlock_slow` takes before waking `th`.
    - Resolution: fixed (`propagate` runs in an `OWNERS` section and reads the next owner while it holds the blocked thread's lock).

### sys/sched/src/lock/rw.rs
- Sites: 6
- Invariants: a read guard exists only while the word counts its hold with no writer bit; a
  write guard only while the writer bit is set by its thread; `Sync` needs `T: Send + Sync`,
  `Send` needs `T: Send`; guards are neither.
- Findings:
  - BUG sys/sched/src/lock/rw.rs:124: `writer_running` dereferences the owner taken from the
    lock word after the writer may have released, exited and been freed; see
    sys/sched/src/lock/mutex.rs:99 (same scenario, same fix).
    - Resolution: fixed (`writer_running` loads the word again inside an `OWNERS` section).
  - UNSOUND sys/sched/src/lock/rw.rs:54: the reader count is 16 bits and `read` adds to it with
    an unchecked `fetch_add`. 65,536 read holds at once (guards leaked with `mem::forget` in a
    loop, or that many threads sleeping with a read hold on one `SxLock`) carry out of the count:
    the word then shows no readers and no writer bit, `try_write` succeeds, and a `&mut T` exists
    beside live `&T`s. The carry also lands in the owner field. `std`'s `Rc`/`RwLock` abort on
    the equivalent overflow; check the count in the read path (panic at the limit) or widen it.
    - Resolution: fixed (a reader that finds the count's top bit set gives its count back and panics; the read path tests it with the same instruction as the writer bits).

### sys/sched/src/lock/witness.rs
- Sites: 3
- Invariants: `Thread::held` is touched only by the thread itself; lock classes are statics.
  Debug builds only (`ENABLED`).
- Findings:
  - UNSOUND sys/sched/src/lock/witness.rs:133: `held()` makes `&'static mut Held` from the
    current thread's cell on every call. "Only the current thread touches it" does not exclude an
    interrupt handler running on that thread: `Mutex::try_lock` and `RwLock`/`SxLock::try_write`
    need no `Sleepable`, so a filter or timer callback may call them, and `acquire_try`/`release`
    then make a second `&mut Held` while the interrupted `acquire`/`release` holds one mid-update
    (an entry written but `len` not yet advanced is overwritten). Mask interrupts around the
    update, or record nothing when `hal::interrupt::active()`.
    - Resolution: fixed (every use of the held list runs with interrupts masked, through `with_held`; debug builds only).

### sys/sched/src/runq.rs
- Sites: 1
- Invariants: the pointer comes from iterating the same queue a moment before, under the same
  `&mut self`; the queue's reference keeps the thread alive.
- Findings: none

### sys/sched/src/thread.rs
- Sites: 9
- Invariants: see lib.rs for `context`/`tls`/`space`/`owner`; `held` is the thread's own; `wchan`
  is dereferenced only under `abort`, which a sleeper takes before it leaves an interruptible
  sleep (checked in wait.rs: the queue is borrowed until then). The FP/SIMD area is allocated and
  freed with the same layout.
- Findings:
  - COMMENT sys/sched/src/thread.rs:531: `saved_frame_pointer` reads `context` without the
    `on_cpu` handoff; the check at line 524 can pass just before another CPU switches the thread
    in and later out, whose `hal::switch` writes the same words. The comment calls the read
    "racy by design", but an unsynchronised plain read concurrent with a write is a data race by
    the language's rules, whatever the caller does with the value. Read the word with
    `read_volatile` (or keep the frame pointer in an atomic) and say so.
    - Resolution: fixed (`with_saved_stack`: one volatile load, `hal::Context::frame_pointer_racy`, under the lock that keeps the stack from being freed; the walk stays inside that stack).
  - (see sys/sched/src/fpu.rs for `fpu_area`, line 641.)
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: `debug` is an `UnsafeCell<Option<Box<..>>>` like `tls`: the thread writes its own while it runs (`set_current_debug`, with interrupts masked), another thread writes it only while this one is off CPU and held there (`while_asleep`, which `kernel/src/ptrace.rs`'s `parked` calls), and the switch-in reads it with the thread claimed. `debug_state` and `set_debug_state` state that contract; they do not touch hardware.

## Subsystems (`sys/`)

### sys/acpi/src/opregion.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume` on a test thread that may block.
- Findings: none

### sys/bufcache/src/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume` on a test thread.
- Findings: none

### sys/bus/src/driver.rs
- Sites: 14
- Invariants: MMIO: `Platform::map_device` mapped at least `B::SIZE` (or `len`) bytes, unmapped only by the grant's drop.
  Interrupt shims: the boxed `IrqShim`, the driver instance and the binding's serializer live until detach step 5 has removed the handler synchronously (a failed start is detached too, manager.rs:1759).
  Binding: the instance is a leaked `Box` freed once at detach step 6; `Send`/`Sync` rest on `Driver: Send + Sync` and one thread running start or detach.
- Findings:
  - UNSOUND sys/bus/src/driver.rs:544: (also :564) `Mmio::block(va)`/`Mmio::new(va, bytes)` trust the address a safe trait method returns (`Platform::map_device`, platform.rs:12, `trait Platform: Sync`). A safe implementation returning a wrong address gives volatile reads and writes anywhere. Make `Platform` an `unsafe trait` with the mapping contract (as `DmaMemory` is), or make the mapping methods `unsafe fn`.
    - Resolution: fixed (`Platform` is an `unsafe trait` with the mapping contract).

### sys/bus/src/gate.rs
- Sites: 3
- Invariants: `new_zeroed().assume_init()`: `Gate` is `PerCpuCounter` (an array of `AtomicI64`) and an `AtomicBool`, for which all-zero is the open gate (checked in sys/sync/src/percpu.rs:181-195).
  Test: `Sleepable::assume` on a host thread.
- Findings: none

### sys/bus/src/gpio.rs
- Sites: 2
- Invariants: `Sleepable::assume` in `GpioPins::drop` (claims are dropped at attach failure or detach, thread context), and in a host test.
- Findings:
  - COMMENT sys/bus/src/gpio.rs:506: the comment states a convention the types do not enforce: a `GpioPins` dropped under a spin lock or from an interrupt would mint a `Sleepable` there. Not memory unsafety (the witness catches the sleep); the comment should say it relies on the driver model's rule that instances and grants are dropped only by attach failure or detach.
    - Resolution: comment corrected.

### sys/bus/src/i2c.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/bus/src/provider.rs
- Sites: 4
- Invariants: `Sleepable::assume` in the drops of `ClockHandle`, `ResetHandle`, `PowerVote` (dropped at attach failure or detach), and in a host test.
- Findings:
  - COMMENT sys/bus/src/provider.rs:251: (also :426, :565) as sys/bus/src/gpio.rs:506: thread context at drop is a convention, not something the code checks.
    - Resolution: comment corrected.

### sys/bus/src/sysctl.rs
- Sites: 2
- Invariants: `Sleepable::assume` in sysctl handlers: the kernel calls node handlers from the syscall path with no spin lock held (the tree in sys/sysctl has no lock of its own; the claim is about its caller in kernel/).
- Findings: none

### sys/cpufreq/src/lib.rs
- Sites: 1
- Invariants: `Sleepable::assume` in a sysctl writer, as sys/bus/src/sysctl.rs.
- Findings: none

### sys/crypto/src/lib.rs
- Sites: 5
- Invariants: the `hal::crypto` routines run only inside `sched::simd()` sections (`Gcm::with`, `Cbc::with`, `with_engine`), on engines built only when `accelerated()`; key pointers come from `Aes::round_keys` (`16 * (rounds + 1)` bytes) or the 240-byte decryption schedule; block counts are `len / 16`.
  The engine reference cannot leave `with` (the closure is generic over its lifetime).
- Findings: none

### sys/drm/src/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/epoch/src/tests.rs
- Sites: 4
- Invariants: test: objects published through an `AtomicPtr` are freed only by a deferred call after a grace period; the last one after the readers are joined.
- Findings: none

### sys/event/src/kqueue.rs
- Sites: 2
- Invariants: `NoteCell`: the note is reached only through `Knote::note_mut`, which takes `&mut Held` of the knote's own kqueue (asserted by pointer), so one `&mut Note` exists per held lock; `Note` is plain data, so `Sync` is justified.
- Findings: none

### sys/gpio/src/acpi_space/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/gpio/src/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/iicbus/src/acpi_space/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/iicbus/src/iic/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/iicbus/src/lib.rs
- Sites: 0
- Invariants: none: the word appears only in a comment and the `forbid(unsafe_code)` attributes.
- Findings: none

### sys/inet/src/export.rs
- Sites: 1
- Invariants: `push<T: Copy>` views a record as bytes: every `T` passed (`Xinpgen`, `Xinpcb`, `Xtcpcb`, with `Xsocket`, `Xsockbuf`, `InConninfo`, `InEndpoints` inside) is `repr(C)` with no implicit padding (sizes added up by hand: 64, 400, 744).
- Findings:
  - COMMENT sys/inet/src/export.rs:197: the function is safe and generic over any `T: Copy`, so the "no padding" condition is the callers' and nothing enforces it; the three present types satisfy it. Bound it by a marker trait (or `regs::DeviceShared`) or make it `unsafe fn`.
    - Resolution: fixed (`push` takes only a `Record`, an `unsafe trait` implemented for the three types).

### sys/inet/src/pcbhash.rs
- Sites: 3
- Invariants: bucket lists: nodes are linked and unlinked under the table's lock; a reader walks them inside a network-epoch section, and an unlinked node (which keeps its `next`) is freed only through `net::view::defer_drop`, after a grace period.
- Findings: none

### sys/inet/src/state.rs
- Sites: 2
- Invariants: `new_state` writes every field of a fresh `Arc<State>` allocation in place before `assume_init`; a `const` pattern naming every field keeps the list complete.
- Findings: none

### sys/iommu/src/domain.rs
- Sites: 3
- Invariants: page-table frames come from `DmaMemory::alloc` (exclusive, mapped at `virt`), are reached only under the domain's table lock or in `Drop`, and are freed only in `Drop`, when the unit no longer walks them (its driver cleared the stream entry first).
  Range arithmetic is bounded before use (`map` rejects ranges past `reach`; `identity_map` and `reserve` clip to the 48-bit space).
- Findings: none

### sys/iommu/src/lib.rs
- Sites: 0
- Invariants: none: the word appears only in the crate documentation.
- Findings: none

### sys/irq/src/lib.rs
- Sites: 26
- Invariants: lines live from `install` until the last handler's `remove`; the list of lines is
  only followed under `LINES`. Dispatch marks the line in its CPU's `RUNNING` slot, fences and
  re-checks the slot; `remove` unlinks, fences, then waits for every mark naming the line, so one
  side always sees the other (checked: also holds for removing one handler of a shared line,
  where the slot stays set and dispatch re-reads the chain after its fence). An interrupt thread
  is joined before its entry and line are freed.
- Findings: none

### sys/mbuf/src/chain.rs
- Sites: 19
- Invariants: a chain owns its nodes (`head`..`tail` through `next`); every node pointer followed is one of them.
  `hint` is null or a node of this chain: `pop_front` clears it when it pops that node, and the chains made by `split_off`, `take` and `replace` start with it null.
  `Send`/`Sync`: as `Mbuf`; `&Chain` only reads and bumps atomic counts.
- Findings:
  - UNSOUND sys/mbuf/src/chain.rs:572: `Chain::prepend` (through `Mbuf::prepend`, mbuf.rs:414) grows the data over `n` bytes of storage that were never written and returns them as `&mut [u8]`; `Chain::fill`/`fill_leading` (:256, :270) keep whatever count the closure returns. See sys/mbuf/src/mbuf.rs:364.
    - Resolution: fixed (through `Mbuf::prepend` and `Mbuf::fill`, which pass the bytes to `hal::mem::freeze` before any slice covers them; see sys/mbuf/src/mbuf.rs:364).
  - COMMENT sys/mbuf/src/chain.rs:128: (also :338, :379, :414) `Mbuf::from_raw` requires a node "with no successor"; these wrap chain nodes that have one, in `ManuallyDrop`, for `set_eor`, `bytes_mut` and `share`. Harmless (those methods ignore `next` and nothing is dropped), but the contract as written is not met: relax it to "not dropped while linked".
    - Resolution: comment corrected (the `# Safety` section of `Mbuf::from_raw` in mbuf.rs now allows a linked node that is not dropped).

### sys/mbuf/src/mbuf.rs
- Sites: 29
- Invariants: an `Mbuf` owns its node (an `MSIZE` buffer from the mbuf zone, 16-aligned); `data .. data + len` lies in its inline area, its cluster, or its `Pages`.
  `M_EXT` set means the union's `ext` is live; a cluster's count lives in the `mref` node, which stays allocated until the last reference goes.
  Writable means not read-only and the cluster's count is 1, so `&mut` slices alias no one.
  `Pages` storage is kept alive by the `Arc` in `ext` and never written.
- Findings:
  - UNSOUND sys/mbuf/src/mbuf.rs:364: `Mbuf::fill` hands the closure a `&mut [u8]` over uninitialised zone memory and then grows `len` by whatever count the closure returns (`f(b)?.min(room)`); `Mbuf::prepend` (:414) grows `len` by `n` before the caller has written anything. Safe code such as `m.fill(100, |_| Ok::<_, ()>(100))` or `m.prepend(20)` followed by `m.bytes()` reads uninitialised heap memory, and a header builder that leaves a byte unwritten sends old kernel heap contents out on the wire. No present caller checked misreports (the `uio.copy_in` and driver closures return what they copied). Zero the bytes handed out (the copy-in path overwrites them anyway, so only `prepend` and short copies pay), or make the two functions `unsafe` with "every byte counted was written" as the contract.
    - Resolution: fixed (`Mbuf::fill` and `Mbuf::prepend` pass the bytes they hand out to the new `hal::mem::freeze`, an empty assembly block declared able to write memory, so the bytes are initialized, with whatever the storage held, at no instruction's cost; a byte left unwritten is then old heap contents on the wire, a caller's defect, not undefined behaviour).

### sys/mbuf/src/tests.rs
- Sites: 4
- Invariants: tests: buffers returned to the zone they came from, once.
- Findings: none

### sys/mbuf/src/zone.rs
- Sites: 4
- Invariants: layouts: each zone's size is a nonzero multiple of 16 (the five statics; `alloc`/`free` are `pub(crate)`); a buffer is freed to the zone it came from.
  Per-CPU credit is plain atomics changed in a critical section, so nothing there is memory-unsafe.
- Findings: none

### sys/net/src/link_tests.rs
- Sites: 1
- Invariants: test: `read_unaligned` of an `RtMsghdr` from a reply that holds a whole header.
- Findings: none

### sys/net/src/rtmsg.rs
- Sites: 1
- Invariants: `put<T: Copy>` views a record as bytes: every `T` passed in the crate (`IfMsghdr`, `IfMsghdrl`, `IfaMsghdr`, `IfaMsghdrl`, `IfmaMsghdr`, `RtMsghdr`, with `IfData` and `RtMetrics`) is `repr(C)` with explicit spare fields and no implicit padding (checked by hand).
- Findings:
  - COMMENT sys/net/src/rtmsg.rs:101: as sys/inet/src/export.rs:197: a safe `pub(crate)` generic whose "no padding" condition nothing enforces.
    - Resolution: fixed (`put` takes only a `Record`, an `unsafe trait` implemented for the six message headers).

### sys/net/src/rtsock.rs
- Sites: 1
- Invariants: `read_unaligned` of an `RtMsghdr` (integers, no padding) after `msg.len() >= HDR` is checked.
- Findings: none

### sys/net/src/tests.rs
- Sites: 1
- Invariants: test: as link_tests.rs.
- Findings: none

### sys/net/src/view.rs
- Sites: 3
- Invariants: the published `View` pointer is never null; a view is freed only by a call deferred past a grace period after it was unpublished, and `get` borrows it for a section's lifetime.
  `SendPtr`: the view's parts are `Send + Sync` (`Arc<dyn Link>` with `Link: Send + Sync`, per-CPU counters, plain data).
- Findings: none

### sys/pci/src/config.rs
- Sites: 7
- Invariants: `Ecam::new`'s contract: `va` maps the segment's window for `first_bus..=last_bus`; `addr_of` checks segment, bus, slot, function, offset below 4096 and alignment to the access width before every volatile access.
- Findings: none

### sys/pci/src/msi.rs
- Sites: 2
- Invariants: MSI-X table: mapped by `MsiPlatform::map` for `n * 16` bytes in `enable_msix` (after `offset + len <= bar.size`), written only at entries below `n`, unmapped by `remove` once its last entry is gone.
- Findings:
  - UNSOUND sys/pci/src/msi.rs:151: (also :176) the volatile writes trust the address returned by `MsiPlatform::map`, a method of a safe trait (:42) installed by the safe `set_platform`; and `MsiDomain::remove` (:231, safe, `pub`) unmaps a table on the caller's word that its handlers are gone, while `mask`/`unmask`/`connect` copy the `Source` out of the lock before writing, so a `remove` on another CPU between the copy and the write leaves a write to an unmapped (or reused) address. Both present callers (`Messages::drop`, `VirtioPci::drop`) run after detach removed the handlers. Make `MsiPlatform` an `unsafe trait`, and have `remove` refuse inputs that are still connected or do the table writes under the `sources` lock.
    - Resolution: fixed (`MsiPlatform` is an `unsafe trait`; table writes run in sections of an epoch that `remove` waits for before it unmaps).

### sys/pci/src/tests.rs
- Sites: 2
- Invariants: tests: an `Ecam` over a 2 MiB heap buffer; reads of a leaked fake MSI-X table.
- Findings: none

### sys/sync/src/lib.rs
- Sites: 18
- Invariants: each lock gives its guard exclusive access to `value` (ticket or flag held);
  `Sync`/`Send` for the locks need `T: Send`. `Once`: the value is written once under `SETTING`
  and read only after `SET` is seen with Acquire. The stored hook pointers are only ever function
  pointers of the transmuted type.
- Findings:
  - UNSOUND sys/sync/src/lib.rs:161: `SpinGuard<'_, T>` (and `PreemptLockGuard`, line 297,
    `DelayLockGuard`, line 403) are auto-`Sync` whenever `SpinLock<T>: Sync`, that is for any
    `T: Send`, yet `&SpinGuard` derefs to `&T`. With `T = Cell<u32>` (which is `Send`, not
    `Sync`) two threads sharing `&'static SpinGuard<Cell<u32>>` (a leaked guard of a static
    lock) race on the cell from safe code. This is the hole `std` closed for `MutexGuard` with an
    explicit `unsafe impl<T: Sync> Sync`. The guards are also auto-`Send`, which lets one restore
    the interrupt state or leave the critical section on a CPU that did not enter it. Add a
    `PhantomData<*const ()>` field (as `MutexGuard` in sys/sched has) and, if sharing is wanted,
    `unsafe impl<T: Sync> Sync`.
    - Resolution: fixed (a `PhantomData<*const ()>` field in the three guards, so none is `Send`, and `unsafe impl<T: Sync> Sync` for each).

### sys/sync/src/percpu.rs
- Sites: 1
- Invariants: a row is atomics only, for which zeroed bytes are a valid value.
- Findings: none

FILES: 54 reviewed of 54

### sys/usb/src/lib.rs
- Sites: 0
- Invariants: none: the word appears only in a comment and the `forbid(unsafe_code)` attributes.
- Findings: none

### sys/usb/src/ugen/fs/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/vfs/src/cache.rs
- Sites: 8
- Invariants: bucket lists are changed under the bucket's lock and read under it or inside a section of the cache's epoch; an unlinked node keeps its `next` and is freed only by `free_after_grace`, after `EPOCH.synchronize`.
  What `Reader::find` returns borrows the reader's section.
  `Retired: Send`: an unlinked node belongs to its retirer; `Entry` holds only `Weak<Vnode>` and bytes.
- Findings: none

### sys/vfs/src/lockf.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/vfs/src/namei.rs
- Sites: 2
- Invariants: lockless walk: a vnode is peeked through a pointer whose allocation stays for the epoch section (a held `Arc`, a cache entry's `Weak`, or a mount's published root).
  `Here::Root`: the mount's table holds a strong reference to a published root until unmount has cleared `mounted_root` and waited out the readers (`cache::synchronize`).
- Findings:
  - BUG sys/vfs/src/namei.rs:653: the invariant for `Here::Root` does not hold: `Vnode::inactive` (vnode.rs:683-684) reclaims an unlinked vnode with no uses without checking `is_mount_root()` (as `prune`, `reclaim_if_idle` and `reclaim_if_idle_held` do), and `Vnode::reclaim` takes it out of the mount's table (`mount.forget`) while the covered vnode's `mounted_root` still points at it. Scenario (root): mount nullfs of `/a` on `/b`; `rmdir /a` (allowed: the lower directory is not covered; tmpfs sets `nlink = 0`; `notify_unlinked` spares the nullfs root because it is a mount root); open and close `/b`: the last `VnodeUse` drop runs `inactive`, nullfs's `need_inactive` and `attr` report `nlink == 0`, the root is reclaimed and its last `Arc` dropped. Its allocation survives only through `Mount::root`'s `Weak`. The next lockless lookup through `/b` by root follows the stale `mounted_root`, and `take()` does `Arc::increment_strong_count` on a count of 0 and returns an `Arc` to a dropped `Vnode`: its fields (`mount`, the state lock) are used after drop and dropped a second time later. Without the `Weak` it would be a plain use after free. Fix: `inactive` must not reclaim a mount root (the same `is_mount_root()` check as the reclaimer), or `reclaim` of a published root must clear the covered vnode's `mounted_root` and call `cache::synchronize()` before the table lets go; a debug assertion in `Mount::forget` that the vnode is not a published root would catch other paths (`Vnode::reclaim` is a safe `pub fn`).
    - Resolution: fixed (`Vnode::inactive` does not reclaim a mount's root; it goes at unmount).

### sys/vfs/src/tests.rs
- Sites: 1
- Invariants: host test: `Sleepable::assume`.
- Findings: none

### sys/vfs/src/vnode.rs
- Sites: 3
- Invariants: `Peek::of` reads only `Copy` fields set at creation and atomics, through raw field pointers, of a vnode whose allocation stays (its value may already be dropped; a drop leaves those bytes as they were).
  `Sleepable::assume` in `VnodeUse::drop`: use references are dropped in thread context.
- Findings:
  - COMMENT sys/vfs/src/vnode.rs:765: as sys/bus/src/gpio.rs:506: thread context at the drop of a `VnodeUse` is a convention (a use reference dropped under a spin lock or in an epoch section would mint a `Sleepable` there); not memory unsafety.
    - Resolution: comment corrected.
  - (the cause of the BUG at sys/vfs/src/namei.rs:653 is here, at :683-684.)

### sys/virtio/src/lib.rs
- Sites: 0
- Invariants: none: the word appears only in a comment and the `forbid(unsafe_code)` attributes.
- Findings: none

### sys/virtio/src/tests.rs
- Sites: 2
- Invariants: test: a fake `DmaMemory`, a bump allocator over a leaked arena whose allocations are disjoint and never reused.
- Findings: none

### sys/vm/src/dma.rs
- Sites: 26
- Invariants: `DmaMemory` (unsafe trait): `alloc` gives exclusive, mapped, contiguous memory below `below`; `virt`/`phys` translate within it.
  `DmaCoherent`: `n` elements in `bytes` of zeroed memory, page-aligned base, every access index- or offset-checked and volatile; freed (after the IOMMU unmap) at drop.
  `DmaBuf` (unsafe trait): each range is readable while the buffer lives and writable while it is mapped for the device to write; `Mapped` owns the buffer meanwhile.
  Bounce pages hold `total()` bytes, copied range by range; pool buffers are disjoint pieces of chunks the pool frees at drop (`PoolBuf` borrows the pool).
- Findings:
  - UNSOUND sys/vm/src/dma.rs:467: `size_of::<T>() * n.max(1)` is unchecked, and the release profile has no overflow checks: a wrapped product allocates a small block while `n` is kept as given, so `read(i)`/`write(i)` with `i < n` reach past the allocation. No present caller passes a count that large (queue sizes are 16- or 32-bit). Use `checked_mul` and return `DmaError::Unsatisfiable`.
    - Resolution: fixed (`checked_mul` and `checked_next_multiple_of`, returning `DmaError::Unsatisfiable`).
  - COMMENT sys/vm/src/dma.rs:528: the `Sync` justification ("concurrent volatile accesses of POD") does not cover `copy_to_slice`/`copy_from_slice` (:676, :691), which are plain `copy_nonoverlapping` through `&self`: two threads on overlapping ranges race in safe code. State that callers serialize a range's CPU accesses (as the device hand-over already requires), or take `&mut self` for the copies.
    - Resolution: comment corrected.
  - COMMENT sys/vm/src/dma.rs:809: `heap_range` cuts a mapped heap block into 4096-byte ranges from `ptr`, each translated by `mapped_alias` on its first byte, which is right only if `ptr` is page-aligned (a range that crossed a page would run on into the next direct-map page, which is not the block's next page; the bounce copies at :1118 and :1207 would then touch the wrong frame). `Vec<u8>` and `Box<[u8]>` over `MAPPED_MIN` come page-aligned from `alloc_mapped`, so it holds; the condition is not written down or asserted.
    - Resolution: fixed (the ranges are cut at page boundaries wherever the block starts in its page).

### sys/vm/src/dma/tests.rs
- Sites: 10
- Invariants: tests: a fake `DmaMemory` over a leaked arena with a page bitmap; buffers and bounce pages are arena bytes the test reserved.
- Findings: none

### sys/vm/src/object.rs
- Sites: 13
- Invariants: `PageRun`: each range is part of a page of `object`, which the run holds by `Arc` and counts in `io`, so the page is not freed while it lives (`truncate` keeps pages of an object others hold; `drop_clean_in` checks `io` under the lock).
  `FreshPages`: pages allocated to the value alone until taken or freed at drop; slices hold it by `Arc`.
  `IoBuf` as `DmaBuf`: its variant's ranges; `copy_from` writes through `&mut self`.
- Findings:
  - UNSOUND sys/vm/src/object.rs:829: `PageRun::contiguous` returns `&[u8]` into an object page that the run does not own exclusively: a user mapping or a `write` through the object may change it meanwhile (the type's own documentation says so, and `DmaBuf` lends such ranges "by address, not as references" for that reason). A shared slice over memory written concurrently is a data race in safe code; `to_vec` (:840, :1014) has the same race for the length of a copy. Return a copy, or a raw range the caller reads with `read_volatile`/`copy_nonoverlapping`.
    - Resolution: fixed (`to_vec` copies through the addresses, with no slice; `contiguous` is an `unsafe fn`). Its one caller, `sendfile`'s page lent to an mbuf, cannot meet the contract: `mbuf::Pages::bytes` returns a slice, and reading mbuf data by address is a redesign of the mbuf readers.
  - UNSOUND sys/vm/src/object.rs:72: `PageOps::page_ptr` is a method of a safe trait, and its result is read (:829, :840, :1014), zeroed (:969), written (:1103) and handed to devices as DMA memory. A safe implementation returning a pointer that is not the page's fixed address for its allocated life gives writes anywhere. Make `PageOps` (or this method) `unsafe` with that contract.
    - Resolution: fixed (`PageOps` is an `unsafe trait` with the address contract).
  - UNSOUND sys/vm/src/object.rs:2590: `free_range` is a safe `pub fn` that frees frames on the caller's word that "no page table maps [them] any more" (as `Evicted::free`, :395), and it tests `io` before taking the object's lock, where `drop_clean_in` (:1743) tests it under the lock: a transfer that takes its guard and looks its pages up between the test and the lock gets frames that are then freed under it. Not reachable now as far as I could see (it is called for one-mapping anonymous objects, which no transfer lends pages of). Move the test under the lock; consider `unsafe fn` for the two frees.
    - Resolution: fixed (`io` is tested again under the object's lock before any page is taken out). The unmapped-range rule of `free_range` and `Evicted::free` is left as documentation: `truncate`, `deallocate` and the drop of an object's last reference free frames under the same rule, since an object does not know the page tables that map its pages; `unsafe fn` on these two would not close it, and tracking every mapping in the object is a redesign.

### sys/vm/src/slab.rs
- Sites: 70
- Invariants: `PageSource` (unsafe trait): blocks are exclusive, writable, aligned to their size.
  Slabs: a header at the block's start, found from an object by masking with the slab size; lists and headers are touched only under the class's lock; the free list runs through free objects' first word (every class is 16-aligned); a slab on the available list has a free or a never-used object.
  Magazines: a CPU's two are touched only by that CPU, from thread context inside a critical section; interrupt handlers go to the classes; depot lists only under the depot's lock; `count <= capacity(size) <= MAG_SLOTS`.
  Class choice depends only on the layout (and the heap's fixed zones), so `dealloc` finds the class `alloc` used; large blocks are aligned to their size, mapped ones recognised by `is_mapped`.
- Findings:
  - COMMENT sys/vm/src/slab.rs:816: the `&mut CpuMags` is exclusive only if nothing called inside the closure comes back into the heap on this CPU: `alloc_refill`, `free_flush` and `new_mag` call `PageSource::alloc_pages`/`free_pages` while it is live, so a page source that allocates or frees heap memory in those (a `Vec` that grows, a log line that formats into a `String`) would make a second `&mut` to the same magazines and corrupt them. The condition belongs in the comment and in `PageSource`'s safety contract.
    - Resolution: comment corrected (also in `PageSource`'s `# Safety` section).
  - COMMENT sys/vm/src/slab.rs:468: the `Sync` comment says a CPU's magazines are touched "with interrupts masked (see `with_magazine`)"; the code (`with_mags`) uses a critical section with interrupts on and relies on interrupt handlers bypassing the magazines (`hal::interrupt::active()`).
    - Resolution: comment corrected.
  - COMMENT sys/vm/src/slab.rs:979: `stats` makes `&AtomicUsize` to `cached` inside the `UnsafeCell<CpuMags>` while the owning CPU may hold `&mut CpuMags` over the whole struct (and stores to `cached` through it at :821): no data race, but the shared reference overlaps a live exclusive one. Keep `cached` outside the cell.
    - Resolution: fixed (the counts are an array of atomics beside the cells, outside them).

FILES: 48 reviewed of 48

## The kernel (`kernel/`)

### kernel/src/acpi.rs
- Sites: 1
- Invariants: firmware tables: a range inside a memory-map region of a RAM kind is mapped in the
  DMAP for the life of the kernel.
- Findings:
  - UNSOUND kernel/src/acpi.rs:26: `DmapMem::bytes` is a safe function that returns
    `&'static [u8]` over any range the memory map calls RAM (`is_ram()` includes `Free`, `Kernel`,
    `BootData`), not only the ACPI kinds the comment relies on ("ACPI tables are never
    reclaimed"). A table pointer (from the RSDP, XSDT, or FADT) that names ordinary RAM gives a
    shared slice over memory the kernel writes. Limit it to `AcpiReclaimable`/`AcpiNvs`/runtime
    kinds, or copy out through raw reads.
    - Resolution: fixed (only memory of the ACPI and runtime kinds is read, which the kernel never writes or allocates; other RAM is refused).

### kernel/src/acpi_bus.rs
- Sites: 6
- Invariants: AML region accesses: `va_of` gives a mapping (the DMAP for RAM, a kept device
  mapping otherwise) that covers the access within one page; wide accesses only when aligned.
  Ports: the ones AML declares.
- Findings:
  - COMMENT kernel/src/acpi_bus.rs:60: (and :81) the `_ =>` arm reads or writes 8 bytes for any
    width other than 2 or 4, while `va_of` checked only `bytes`. The `Ops` contract says 1, 2, 4,
    or 8 and the present callers (`sys/acpi` cpc/cppc, the AML field code) keep to it; the
    comment should say the width is trusted to be one of those, or the arm should match `8` and
    refuse the rest.
    - Resolution: fixed (a width other than 1, 2, 4 or 8 is refused).
  - COMMENT kernel/src/acpi_bus.rs:81: the comment does not say that AML may name any RAM
    address (kernel memory included) and the write goes through the DMAP; that it is trusted
    firmware code, as on FreeBSD, is the missing condition.
    - Resolution: comment corrected.

### kernel/src/aio.rs
- Sites: 1
- Invariants: `Plain for Aiocb`: `repr(C)`, integers and a `Sigevent`, padding as explicit
  fields (checked field by field: no implicit padding).
- Findings: none

### kernel/src/beep.rs
- Sites: 3
- Invariants: PIT counter 2 and port B belong to the speaker; `ACQUIRED` and the beep lock
  serialise the port writes.
- Findings: none

### kernel/src/bench.rs
- Sites: 6
- Invariants: raw allocations freed with the same layout or leaked; the HPET block mapped in
  `run` for good; `Fire` is declared before its pinned `Timer`, which drains on drop.
- Findings: none

### kernel/src/boot.rs
- Sites: 4
- Invariants: the loader's handoff and its tables are boot data in the DMAP, never reclaimed;
  the header is validated before the rest is read.
- Findings:
  - UNSOUND kernel/src/boot.rs:54: `phys_bytes` is a safe `pub(crate)` function that turns any
    `PhysRange` into `&'static [u8]` (only `dmap(start)` is checked). Its callers pass boot-data
    ranges (`md.rs`, `symbols.rs`) or ranges checked against the memory map (`firmware.rs`
    `read_kept`), so nothing misuses it today; it should be `unsafe fn` or check the range
    against the memory map itself.
    - Resolution: fixed (`unsafe fn`; its four callers say what the range is).

### kernel/src/capsicum.rs
- Sites: 1
- Invariants: `Plain for CapRights`: two `u64`.
- Findings: none

### kernel/src/console.rs
- Sites: 11
- Invariants: the serial port's registers and the framebuffer are mapped by the loader for
  good; the early console's pixel slice is dropped before `vt` is given one; the log ring is
  RAM in the DMAP with the console its only user; the lock is broken only on the panic path.
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review): `PanicMessages::read`
  forces the console lock when `try_lock` fails, as `print_panic` does, to copy log text into the
  dump. Its one caller is the panic path's `dump`, on the CPU that won `PANICKING`, after
  `stop_others` and with interrupts off; the NMI report path never calls it. It holds `&mut Sinks`
  only for one `read_from` copy, and `print_panic` is not running on another CPU then (only the
  panicking CPU prints once the others have stopped, or the wait for them ended: the BUG recorded
  below for the NMI path applies to a late CPU, not to this call). The text may be torn if a CPU
  that did not stop is still logging, which the dump documents as best effort.
- Findings:
  - BUG kernel/src/console.rs:842: `print_panic` calls `CONSOLE.force()` whenever `try_lock`
    fails, and its comment ("one CPU in Phase 1 ... the holder ... will not run again") is no
    longer true. `panic::nmi` (`nmi_report`, `out!`) prints through it on a diagnostic NMI
    without stopping anything: if another CPU is in `kprintln!`, or the interrupted code on
    this CPU holds the lock, the NMI makes a second `&mut` to the console state while the
    holder is live, and the holder then goes on running (the NMI returns). The panic paths call
    `smp::stop_others` first, which covers them except for a CPU that did not stop in time.
    Fix: on the NMI path skip (or buffer) the output when the lock is held, and rewrite the
    comment to state the real condition (every other CPU stopped, the holder never resumes).
    - Resolution: fixed (the lock is forced only once the other CPUs are stopped; before that the report waits up to 100 ms for it).

### kernel/src/coretemp.rs
- Sites: 4
- Invariants: thermal MSRs read or cleared with the fault-tolerant accessors, on the CPU the
  sensor belongs to.
- Findings: none

### kernel/src/devctl.rs
- Sites: 1
- Invariants: `Sleepable::assume` in test code, which runs in threads.
- Findings: none

### kernel/src/devices.rs
- Sites: 2
- Invariants: port I/O for drivers: the port was computed by the bus from a resource it granted.
- Findings: none

### kernel/src/devstat.rs
- Sites: 1
- Invariants: the statistics pages are freshly allocated, zeroed, never freed, and only accessed
  as `AtomicU64`.
- Findings: none

### kernel/src/firmware.rs
- Sites: 11
- Invariants: runtime services run under the firmware table with interrupts off, FP state
  saved, one at a time (`RUNTIME` lock); every pointer passed is kernel memory with the length
  the service is told.
- Findings:
  - UNSOUND kernel/src/firmware.rs:185: (and :200, :218) `get_variable`, `next_variable_name`,
    and `set_variable` are safe functions whose soundness needs `name` to hold a NUL ("the
    caller checks"); without one, firmware reads past the slice. The only callers
    (`efidev.rs` `terminated_name`, and the `contains(&0)` check in `var_next`) do check. Check
    in these functions, or take a type that proves the terminator.
    - Resolution: fixed (each of the three returns `EINVAL` when `name` holds no NUL, within the room for `next_variable_name`).

### kernel/src/firmware_call.rs
- Sites: 1
- Invariants: the SiP call's only memory effect is on the SCMI shared-memory window named by
  its arguments.
- Findings:
  - UNSOUND kernel/src/firmware_call.rs:26: `Conduit::scmi_smc(page, offset)` is a safe method
    and the kernel passes both values to Trusted Firmware unchecked; the comment's claim that
    only the reserved window is touched holds only if the driver passes that window. A wrong
    page makes firmware read and write 128 bytes of any memory. Check `page`/`offset` against
    the resource the bus granted `sky1_pd`, or fix them when the grant is made.
    - Resolution: fixed (the call is refused unless the 128-byte window overlaps no RAM of the memory map).
    - Corrected 2026-12-03: that refused the Orange Pi 6 Plus's real window (`0x84380000`, firmware memory that the direct map covers), so `sky1_pd` and the GPU behind it did not attach on the board; found by the board test. The call is now refused only for memory that is the kernel's to use, and a kernel test checks both sides against the machine's map.

### kernel/src/fs/cd9660.rs
- Sites: 1
- Invariants: `Sleepable::assume`: pagers fill in thread context with no map lock held.
- Findings: none

### kernel/src/fs/devfs.rs
- Sites: 1
- Invariants: `Sleepable::assume` in test code.
- Findings: none

### kernel/src/fs/fifo.rs
- Sites: 1
- Invariants: `Sleepable::assume` in `Drop for FifoFile`: an open file's last reference is
  dropped in thread context with no spin lock held.
- Findings: none

### kernel/src/fs/mod.rs
- Sites: 3
- Invariants: `Sleepable::assume` on the boot thread and at process creation; the descriptor
  table read without its lock only by the process's one thread while nothing shares the table.
- Findings:
  - UNSOUND kernel/src/fs/mod.rs:713: `start_at` takes any `&Process`, but the unlocked read is
    sound only when `p` is the calling thread's own process (`sole_user_of_files` says `p` has
    one thread, not that the caller is that thread). A caller acting on another process's
    behalf with `At::Fd` would read the table while that process's thread changes it under the
    lock. Today `At::Fd` is built only in `syscall/` for the current process. Add the condition
    to the comment and assert `p` is the current process (or take the lock otherwise).
    - Resolution: fixed (the unlocked read only when `p` is the caller's own process; the lock otherwise).

### kernel/src/fs/msdosfs.rs
- Sites: 1
- Invariants: `Sleepable::assume`: node operations and pagers run in thread context.
- Findings: none

### kernel/src/fs/ufs.rs
- Sites: 1
- Invariants: `Sleepable::assume`: node operations run in thread context under vnode locks.
- Findings: none

### kernel/src/fs/uio.rs
- Sites: 3
- Invariants: `Plain` for `Iovec`, `Flock`, `Xvfsconf`: `repr(C)`, integers and byte arrays,
  padding explicit (checked field by field).
- Findings: none

### kernel/src/gopkms.rs
- Sites: 1
- Invariants: the loader's framebuffer mapping lasts for good; the copy is clamped to it.
- Findings:
  - COMMENT kernel/src/gopkms.rs:28: the same memory is also held by `vt` as a
    `&'static mut [u32]` (`console::take_framebuffer`). The comment argues that `vt` does not
    draw meanwhile, but a write through another pointer into memory under a live `&mut` is
    outside what the reference allows whether or not `vt` draws. `vt::Display` should hold a
    raw pointer and length (volatile writes), as device memory shared with another writer.
    - Resolution: fixed (`vt::Display` holds a `vt::Pixels` object, in the kernel a raw pointer and a length, `console::FramePixels`; no reference to the framebuffer is made once the early console is gone).

### kernel/src/hwpstate_amd.rs
- Sites: 8
- Invariants: CPPC MSRs exist per CPUID and change only the core's performance controller;
  MPERF/APERF read only after CPUID leaf 6 says they exist.
- Findings: none

### kernel/src/intc.rs
- Sites: 8
- Invariants: interrupt controller windows are mapped for good before use; per-CPU controller
  setup runs once per CPU with interrupts masked; `IrqCx::assume` only in the dispatcher.
- Findings: none

### kernel/src/its.rs
- Sites: 2
- Invariants: the ITS control frame is mapped for good; the LPI configuration and pending
  tables belong to the GIC from `enable_lpis` on.
- Findings:
  - BUG kernel/src/its.rs:344: the comment says both tables are "handed to the GIC for good",
    but they are `DmaCoherent` values that free their memory on drop, and every error return
    after a successful `enable_lpis` drops them: `NotCoherent` two lines below (LPIs were just
    enabled on that redistributor), a failure on a later CPU, `NoMemory`, `set_baser`, the
    `CBASER` check, a command or sync error (which also drops `queue` and the ITS tables with
    `GITS_CTLR` enabled). The redistributors keep `PROPBASER`/`PENDBASER` pointing at freed
    pages, which the allocator hands out again while the GIC may read and write them. Fix:
    leak the tables (`mem::forget`, or a static) as soon as `enable_lpis` returns `Ok`, and
    disable the ITS before its tables and queue are dropped on a later error.
    - Resolution: fixed (the tables are never freed once the redistributor has their addresses).

### kernel/src/kinfo/file.rs
- Sites: 12
- Invariants: `Plain` impls for `KinfoFile<U>` and the eleven `Kf*` unions: integers and byte
  arrays, every `kf_un` 304 bytes at alignment 8, sizes pinned by abi's const asserts.
- Findings:
  - UNSOUND kernel/src/kinfo/file.rs:37: `unsafe impl<U: Plain> Plain for KinfoFile<U>` holds for
    any `Plain` `U`, but `KinfoFile<U>` has no padding only when `U` is 8-aligned and a multiple of
    8 bytes (`kf_un` sits between an `i64` and a `u16`). `KinfoFile<u8>` or `KinfoFile<[u8; 3]>`
    would be `Plain` with padding bytes that `bytes_of`/`UserPtr::write` copy out. No present use
    (only the `Kf*` types). Fix: implement per `Kf*` type, or bound `U` by a sealed marker trait.
    - Resolution: fixed (`U` is bounded by an `unsafe` marker trait, `KfUnion`, whose sizes are checked at compile time).

### kernel/src/kinfo/misc.rs
- Sites: 4
- Invariants: `Plain` impls (KinfoSigtramp, KinfoVmLayout, KinfoKnote, KinfoLockf): layouts
  computed, no padding. Unsafe sites only were read.
- Findings: none

### kernel/src/kinfo/mod.rs
- Sites: 3
- Invariants: `Plain` for KinfoProc (1088 bytes, no padding); `zeroed<T: Plain>` relies on
  all-zero being a valid `Plain`; `sleepable()` asserts thread context for sysctl handlers.
- Findings:
  - UNSOUND kernel/src/kinfo/mod.rs:65: `sleepable()` is a safe `pub(crate)` function that returns
    an owned `Sleepable` made with `Sleepable::assume()`. Any caller (an interrupt handler, code
    under a spin lock) can get the token, and `UserThread::current_cred` (uthread.rs:269) uses a
    `&Sleepable` as proof of thread context and as the bound of a borrow. Its 41 present callers
    are sysctl handlers. Fix: make it `unsafe fn`, or pass the syscall's `&Sleepable` into the
    handlers.
    - Resolution: fixed (`unsafe fn`; each of its 16 callers says why it is in thread context).

### kernel/src/kinfo/stack.rs
- Sites: 1
- Invariants: `Plain` for KinfoKstack (1096 bytes, alignment 4, no padding).
- Findings: none

### kernel/src/kinfo/vm.rs
- Sites: 1
- Invariants: `Plain` for KinfoVmentry (1160 bytes, no padding).
- Findings: none

### kernel/src/ktrace.rs
- Sites: 11
- Invariants: `Plain` impls for the eleven `Ktr*` record headers: integers and byte arrays, no
  padding (layouts computed). No other unsafe code in the file.
- Findings: none

### kernel/src/main.rs
- Sites: 1
- Invariants: `Sleepable::assume` in `kmain` after it became a thread, interrupts on, no locks.
- Findings: none

### kernel/src/memdev.rs
- Sites: 2
- Invariants: `/dev/mem` reads stay within one page of RAM (DMAP) or of a firmware table
  (a temporary device mapping); never device memory.
- Findings:
  - COMMENT kernel/src/memdev.rs:134: the read makes a `&[u8]` over arbitrary live RAM (any
    kernel or user page, written concurrently by its owner), which a shared slice does not
    allow; the comment covers only that the range is mapped. Copy with
    `ptr::copy_nonoverlapping` or volatile reads from the raw pointer, as the firmware branch
    below does.
    - Resolution: fixed (copied through the raw pointer; no slice is made).

### kernel/src/mm/dma.rs
- Sites: 4
- Invariants: `DmaMemory`: blocks are buddy blocks, exclusive until freed, reached through the
  DMAP; `free` recomputes the order from the size, which is right because `vm::dma` always passes a
  size that is a multiple of the alignment (checked at its four call sites), and the buddy
  allocator rejects a wrong order. Cache flushes take a mapped DMAP range.
- Findings: none

### kernel/src/mm/heap.rs
- Sites: 4
- Invariants: `PageSource`: buddy blocks through the DMAP, size-aligned physically and so
  virtually; mapped blocks come from and go back to `kmem` with the size they were allocated with.
- Findings: none
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review): the test kernel
  (`ktest`) has a second `GlobalAlloc`, `Trapped`, that panics once when `NO_ALLOC` is set (a
  kernel dump may not allocate) and otherwise passes every call to `HEAP` unchanged, with the same
  layout, so `HEAP`'s contract is the caller's as before. It is compiled only with the feature;
  the normal kernel's `#[global_allocator]` is `HEAP` itself. The flag is cleared before the panic,
  so the panic report may allocate. No new invariant for `HEAP`.

### kernel/src/mm/kmem.rs
- Sites: 3
- Invariants: a freed block is at least one mapped writable page and no longer anyone's, so its
  first bytes hold the list node; the list is push-only plus swap-all, so no ABA; `drain` reads
  a node before unmapping it.
- Findings: none

### kernel/src/mm/mod.rs
- Sites: 6
- Invariants: per-CPU page magazines: used only by their CPU, inside a critical section, never
  from an interrupt handler (`alloc_pages_for`/`free_pages` test `hal::interrupt::active()` first).
  Page-table frames: RAM in the DMAP, used under the lock of the table they belong to.
  `install_kernel_tables`: the new table maps image, DMAP and console at the addresses in use.
  The `VmPage` array: frames `carve` reserved, never handed out again.
- Findings:
  - COMMENT kernel/src/mm/mod.rs:407: the SAFETY comment says a frame is "used only by the table
    code while it holds the kernel map lock". User tables use `Frames::frame` under
    `AddressSpace::tables`, not the kernel map lock; and `AddressSpace::with_map`
    (kernel/src/mm/space.rs:653) makes a `&mut Frame` to the live kernel root with no lock at all
    while another CPU may hold a `&mut Frame` to the same root under `KERNEL_MAP` (two live `&mut`
    to one frame; in practice only a read of root entries that never change). The comment should
    state the real rule, and the root copy should read through a raw pointer or take `KERNEL_MAP`.
    - Resolution: fixed (a new address space copies the kernel root's entries through a raw pointer, `copy_kernel_half`; no reference to the live root is made without the kernel map's lock).
  - COMMENT kernel/src/mm/mod.rs:619: `from_raw_parts_mut` builds `&mut [VmPage]` over carved RAM
    holding arbitrary bytes, and `VmPage` has an enum field (`PageState`), so the slice does not
    point at valid values as the function's contract asks. `PhysAllocator::new` overwrites all of
    it (`fill(VmPage::RESERVED)`) before reading, so nothing goes wrong today; the comment does not
    mention it. Zero the memory, or write `RESERVED` through the raw pointer, before making the
    slice.
    - Resolution: fixed (every entry is written through the raw pointer before the slice is made).
  - COMMENT kernel/src/mm/mod.rs:419: the `unsafe extern "C"` block of linker symbols has no
    SAFETY comment (the symbols come from `kernel.ld`; only their addresses are taken).
    - Resolution: comment corrected.

### kernel/src/mm/pageout.rs
- Sites: 2
- Invariants: `wait_for_heap` makes a `Sleepable` only after checking the daemon exists,
  preemption is enabled and interrupts are enabled; `DAEMON` holds the address of the page
  daemon's `sched::Thread`, which never exits. Unsafe sites only were read.
- Findings: none

### kernel/src/mm/space.rs
- Sites: 18
- Invariants: object pages are RAM reached through the DMAP, fresh ones used by no one else.
  A resolved page stays its object's while the map lock from `resolve` is held (the page daemon's
  `revoke_all` takes each map lock before pages are freed). `with_current`: the thread's address
  space is always this type and lives until the thread sets another. `activate`: a root whose
  upper half is the kernel's (x86) or a lower-half table with its own ASID (arm64).
  `cred_entered` in `page_fault` only for a fault from user mode.
- Findings:
  - BUG kernel/src/mm/space.rs:1463 (and :622 in `peek`): the SAFETY comment says the resolved
    page is "reached through the DMAP", but `resolve` also returns pages of device objects
    (`Object::device`, `device_at`: a PCI BAR mapped through `/dev/pci`, a framebuffer), whose
    `pfn` is the device's physical address. `KernelPages::page` then gives a DMAP address that is
    not mapped (the DMAP maps RAM ranges only) or panics in `expect("RAM outside the DMAP")`.
    Scenario: a debugger does `PT_READ_D`/`PT_IO`/`PT_WRITE_D` (`rw_memory`, ptrace.rs:1059) on an
    address its child has a device mapping at: the kernel reads or writes through an unmapped
    pointer and dies; where the address happens to be covered it reads device registers through a
    cached mapping. Fix: in `debug_rw` and `peek`, refuse a page whose entry's object
    `is_device()` (or whose `r.attr` is not `WriteBack`), as `entry_info` already tells core dumps
    to skip them.
    - Resolution: fixed (`debug_rw` stops short and `peek` fails for a mapping with a device object in its chain; FreeBSD's `proc_rwmem` reads such pages through a transient mapping, which is not here: the comment says so).
  - UNSOUND kernel/src/mm/space.rs:1418: `timestamp()` is a safe function that makes a `Sleepable`
    with `assume()` and takes the map's sleepable mutex. A caller in an interrupt handler or under
    a spin lock gets a forged thread-context token. Its three callers (ptrace.rs:929, :1119,
    :1125) all have a `&Sleepable`. Fix: take `s: &Sleepable` as the other methods do.
    - Resolution: fixed (it takes the caller's `&Sleepable`).
  - COMMENT kernel/src/mm/space.rs:155: `access` hands a `&mut [u8]` over an object's page and says
    "the object's owner serializes writers". User mappings of the same page write it from user mode
    on other CPUs with no lock, so the `&mut` is not exclusive (the same holds for
    `alloc_copy`'s "no one writes it through the kernel": a shared mapping can write the source
    during the copy). The copies are byte copies of user-visible data, so the effect is the
    expected torn read, but the comment should say that user-mode writers exist and why that is
    acceptable; a raw-pointer interface would not claim exclusivity.
    - Resolution: comment corrected. Left so: `PageOps::access` and `alloc_filled` are `sys/vm`'s, and lend the page as `&mut [u8]` to closures in `sys/vm`, `sys/vfs`, `sys/drm` and the file systems (some 35 uses, 8 implementations): a raw-pointer interface is a redesign of the page cache's copy paths across those crates.
    - Closed 2026-12-03: `PageOps::access` gives the closure a `vm::object::PageBytes` (an address and a length, copied through assembly that the language's rule on racing reads does not reach, `hal::mem::copy_shared`); `alloc_filled` keeps its slice, over a page nothing else has yet. See the sixth review.
  - COMMENT kernel/src/mm/space.rs:478: `with_current` casts `sched::address_space_at()` to
    `AddressSpace`. That is right only while every `sched::set_address_space` call passes this
    type; `set_address_space` is a safe function that takes any `Arc<dyn sched::AddressSpace>`,
    and only a `debug_assert` checks the type. Today every caller (proc.rs, aio.rs, tests.rs)
    passes this type and it is the only implementation. The comment should name that as the
    condition.
    - Resolution: fixed (`sched::set_address_space` is an `unsafe fn` whose rule is the one type; the kernel calls it only from `mm::space::install`, which takes an `Arc<AddressSpace>`).

### kernel/src/net/bpf.rs
- Sites: 3
- Invariants: the callout's argument is the boxed `Weak<Desc>`, declared after the callout so
  dropped after it drains; ioctl structures are integers filled from at most `arg.len()` bytes.
- Findings: none

### kernel/src/net/bridge.rs
- Sites: 8
- Invariants: `Plain` for the bridge ioctl structures: `repr(C)`, integers and byte arrays,
  padding explicit (each checked field by field).
- Findings: none

### kernel/src/net/mod.rs
- Sites: 3
- Invariants: `Plain` for `IfData`, `NdIfinfo`, `In6Addrpolicy`: as above (checked).
- Findings: none

### kernel/src/net/splice.rs
- Sites: 1
- Invariants: `Plain for Splice`: as above (checked).
- Findings: none

### kernel/src/net/sysctl.rs
- Sites: 1
- Invariants: `arp::Stat` is `repr(C)` and all `u64`, so its bytes are initialised.
- Findings: none

### kernel/src/net/tuntap.rs
- Sites: 1
- Invariants: `Plain for Tuninfo`: `i32`, `u16`, `u8`, `u8` (no padding).
- Findings: none

### kernel/src/ntp.rs
- Sites: 2
- Invariants: `Plain` for `Ntptimeval` and `Timex`: integers, padding explicit (checked).
- Findings: none

### kernel/src/pci.rs
- Sites: 1
- Invariants: each ECAM window is mapped for the MCFG entry's buses, never unmapped, reserved
  from drivers.
- Findings: none

### kernel/src/pciio.rs
- Sites: 2
- Invariants: one access of a checked width (1, 2, 4, 8; aligned; inside the BAR) through a
  mapping made for it; ports only inside an I/O BAR no driver holds.
- Findings: none

### kernel/src/power.rs
- Sites: 3
- Invariants: fixed-hardware registers the FADT names, through ports or a fresh device mapping.
- Findings:
  - COMMENT kernel/src/power.rs:87: the 16- and 32-bit `write_volatile` assume the FADT's
    memory register address is aligned to the width; nothing checks it (a misaligned address
    from firmware is a misaligned write). Check the alignment or write bytes.
    - Resolution: fixed (a register address not aligned to the width is not written).

### kernel/src/proc.rs
- Sites: 6
- Invariants: a new thread's `Start` box is owned by whoever holds `arg` (freed by the spawner
  if the thread never started, by `enter` otherwise); TLS registers and the FP image are the
  thread's own; `enter_user` runs last with everything owned moved or dropped.
- Findings: none

### kernel/src/ptrace.rs
- Sites: 19
- Invariants: 14 `Plain` impls (layouts computed, both architectures' `Reg`/`Fpreg`/`Dbreg`; no
  padding). `with_frame`: `dbg.frame` is the frame the thread entered the kernel with, valid
  while the thread is stopped for its debugger; requests are serialized by `trace.busy`, and only
  a request (or the debugger's exit) ends a traced stop (a third party's `SIGKILL` does not).
  FPU area and TLS registers: the thread is off CPU while they are read or written.
  Read: the unsafe sites, `ptrace()`/`request()`, the stop logic in proc.rs and coredump.rs.
- Findings:
  - BUG kernel/src/ptrace.rs:1315: `with_frame` dereferences `t.dbg.frame`, a pointer into `t`'s
    kernel stack, relying on "it is stopped (the request checked)". The request checks that the
    process is stopped (`can_ptrace`), not that `td2` is still one of its threads, and nothing
    clears `dbg.frame` when a thread exits (`Process::thread_exit`); an `Arc<UserThread>` does not
    keep the kernel stack. `ptrace()` looks `td2` up (line 625-645) before the stopped check and
    before the `busy` wait. Scenario (multi-threaded debugger): thread A calls
    `ptrace(PT_SETREGS, tid X)` and has `td2` while the target runs; X exits and its stack is
    freed; another target thread stops and debugger thread C waits for it; A's `can_ptrace` now
    passes and `write_regs` writes a `Reg` through the dangling pointer, into unmapped kernel
    memory or into whichever thread got that stack. (`read_fpregs`/`write_fpregs` are safe here:
    `t.sched()` is `None` after exit.) Narrow race, but a write. Fix: after taking `busy`, check
    that `td2` is still in `p`'s thread list (a parked thread cannot leave while `busy` is held),
    and null `dbg.frame` in `thread_exit`.
    - Resolution: fixed (`ptrace` checks again, once it holds `busy`, that the thread is still the process's; `with_frame` reads the frame with the thread list's lock held).
  - BUG kernel/src/ptrace.rs:1386 (and :1367, :1793): `user_tls`, `read_fpregs` and `xsave_area`
    say "`t` is stopped for its debugger, so off CPU", and `sched::Thread::user_tls` is an
    `unsafe fn` whose contract is "the thread must be off CPU". Core dumps call all three for the
    dumping thread itself, which is running: `coredump::notes` puts the current thread first and
    `thread_notes`/`machine_notes` (coredump.rs:544, :566, :571, :582) call them for it. So every
    core dump breaks the contract: the values read are those of the thread's last switch-out
    (stale TLS bases; on arm64, where `materialize` does nothing, stale FP registers in
    `NT_FPREGSET`), and a preemption during the read saves into the area while a `&mut [u8]` to it
    is live. Fix: for the current thread, read the live registers (`hal::user::tls()`,
    `FpuImage::saved()`), and keep the off-CPU path for the others.
    - Resolution: fixed (for the calling thread the live registers and thread pointers are read; the read path makes a shared slice).
  - COMMENT kernel/src/ptrace.rs:1311: the comment says "nothing else touches the frame". The
    stopped thread's own stack frames hold live `&mut TrapFrame` borrows of it (`syscall::entry`'s
    and `user_return_work`'s `frame`), which it uses again when it resumes, and for `PT_CLEARSTEP`
    on oneself and for the dumping thread in a core dump the caller is that thread. The `&mut`
    made here aliases those. The thread is asleep (or is the caller), so there is no concurrent
    access, but the comment should state that this is the rule relied on.
    - Resolution: fixed in the third pass (`with_frame` makes no reference: it reads the frame whole through the pointer, runs the closure on the copy, and writes it back).
- Self-review, 2026-12-10 (Claude Sonnet 5.5, solo; not an independent review), hardware breakpoints and watchpoints: New `unsafe`: `read_dbregs` and `write_dbregs` call `Thread::debug_state` and `set_debug_state` inside `parked`, which runs its closure while the thread is off CPU and held there, and `sched::set_current_debug` for a user thread's own state; `debug_hit` and `clear_dbregs` set only the running thread's own (`DR6` bits; none at `exec`). The states they store come from `machdep::set_dbregs`, which checks what the hardware routines rely on (see the arch sections). Request data is copied through `UserPtr` as for the other register sets.

### kernel/src/qemu.rs
- Sites: 1
- Invariants: port 0xf4 is `isa-debug-exit`, present whenever the flag is set.
- Findings: none

### kernel/src/shared_page.rs
- Sites: 6
- Invariants: the page is never freed (its object is shared and kept); only the holder of
  `WRITER` writes the time keeping; readers use the generation as a seqlock.
- Findings:
  - COMMENT kernel/src/shared_page.rs:217: `ptr::read_volatile(th)` of a slot the windup may
    be writing is a racing non-atomic read; the generation check discards the value, but the
    comment should say the race is deliberate and that only plain integers are read (as
    FreeBSD's `binuptime` does), since "read volatilely" does not make it race-free.
    - Resolution: fixed (the words the kernel reads are loaded and stored atomically, a word at a time; no reference to a slot and no data race).

### kernel/src/signal/aarch64.rs
- Sites: 3
- Invariants: `Plain` for McontextArm (880 bytes), Ucontext<McontextArm> (960), SigframeArm (1040):
  alignment 16, explicit tail pad, no implicit padding. Unsafe sites only were read.
- Findings: none

### kernel/src/signal/mod.rs
- Sites: 21
- Invariants: `FpuImage`: one allocation of `hal::fpu::area_size()` bytes at `hal::fpu::ALIGN`,
  owned by the image; the per-CPU cache hands a pointer to one owner at a time (atomic swap /
  compare-exchange) and every image has the one size. `load`: the image was checked to load
  without a fault (`prepare_context` masks MXCSR, rejects XSTATE_BV bits outside XCR0 and the
  compacted format, zeroes the header). `set_tls`/`set_tls2`: addresses below `USER_END`.
  `cred_entered` in `user_return_work`: after the entry's handler has returned.
  Read: lines 545-800 and 1290-1365 and `prepare_context`/`fpu_image` in x86_64.rs.
- Findings: none

### kernel/src/signal/x86_64.rs
- Sites: 3
- Invariants: `Plain` for McontextX86 (800 bytes), Ucontext<McontextX86> (880), SigframeX86 (976):
  checked by hand, explicit pads, no implicit padding.
- Findings: none

### kernel/src/smp.rs
- Sites: 4
- Invariants: per-CPU blocks are zeroed and leaked (all-zero is valid for both `CpuBlock`
  types); the low trampoline pages are reserved and touched by one CPU until the SIPI.
- Findings:
  - BUG kernel/src/smp.rs:176: when a started CPU does not check in within a second, `start`
    returns false, `start_cpus` (line 73) reuses the same logical `CpuId` for the next
    hardware CPU, and on x86 `arch_start` overwrites the one trampoline page's `DATA_STACK`
    and `DATA_ARG`. The code itself notes such a CPU "might still come up" (line 79): if it
    does (a slow host, a late SIPI), it either reads the next CPU's stack and `ApStart` from
    the trampoline, or keeps its own but shares the logical number, so two CPUs run with one
    stack or one set of per-CPU state (`QUEUES[cpu]`, the scheduler's per-CPU data). The
    comment at 174 ("ours") lacks the condition that no earlier CPU can still read the page.
    Fix: after a timeout do not reuse the number or the trampoline (consume the number, or
    stop starting CPUs), or have the trampoline acknowledge that it has taken its data.
    - Resolution: fixed (a CPU that does not check in is counted lost, its stack is kept, and no further CPU is started).
  - COMMENT kernel/src/smp.rs:35: `leak_zeroed<T>` is a safe generic function whose soundness
    needs "all-zero is a valid `T`"; both callers satisfy it, but it should be `unsafe fn` (or
    bounded by a marker trait) so the condition is stated where it is used.
    - Resolution: fixed (`unsafe fn`).

### kernel/src/softclock.rs
- Sites: 12
- Invariants: the list links and `func` are touched only under `LIST`'s lock; a callout is
  pinned and leaves the list (and its handler finishes) before it is dropped.
- Findings:
  - BUG kernel/src/softclock.rs:164: `drain` (and so `Drop`) does not stop a handler from
    re-arming its own callout, which the periodic users do (`Timerfd::expire`,
    `PosixTimer::expire`, in `timers.rs`). Interleaving: thread D runs `timer.drain()` and
    `unqueue()`; the handler, still running on the softclock thread, calls `reset` and
    returns; `RUNNING` is cleared; D reads `queued == false` and `RUNNING != me` and returns
    with the timer armed. In `Drop` the `timer` field is then dropped, but if the timer fires
    first, `fire` links the callout into `LIST` and the box is freed while linked: the
    softclock thread next dereferences freed memory (lines 209 to 217), and the handler runs
    with a dangling `arg`. Reachable from user space by closing a `timerfd` with a short
    interval (or `timer_delete`/`exec` on a periodic POSIX timer, which drop without
    disarming) while its handler runs; the window is narrow. The users that clear an `armed`
    flag under their own lock first (`KqTimer::detach`, `Timers::exit`) are safe. Fix: a
    "dying" flag set by `drain` under `LIST`'s lock that makes `reset` do nothing, or loop in
    `drain` until one pass finds the timer disarmed, the callout unqueued and not running
    with no handler having run in between (a generation count).
    - Resolution: fixed (`drain` sets a flag under the list's lock that makes `reset` do nothing, FreeBSD's `cc_exec_waiting`, and waits for the handler).

### kernel/src/stress.rs
- Sites: 2
- Invariants: FP stress threads are spawned with FP state; the buffers have the sizes
  `load_call_store` documents.
- Findings: none

### kernel/src/swap.rs
- Sites: 2
- Invariants: `Sleepable::assume`: the pager is called by the page daemon or from a fault in
  thread context with no lock a sleep may not hold.
- Findings: none

### kernel/src/syscall/event.rs
- Sites: 9
- Invariants: `Plain` for Pollfd and Kevent; byte views of `Vec<Pollfd>`, `Vec<u64>`, `[Kevent]`
  whose lengths are the vectors' own; the `MaybeUninit<Kevent>` array is viewed only as far as it
  was written (`room`), and `Kqueue::collect` returns at most `out.len()`.
- Findings: none

### kernel/src/syscall/fsops.rs
- Sites: 2
- Invariants: `Plain` for UfsArgs (144 bytes) and MsdosfsArgs (456): no padding.
- Findings: none

### kernel/src/syscall/io.rs
- Sites: 4
- Invariants: `Plain` for Stat and Statfs; `files.get_unlocked()` when the process has one thread
  and its table is not shared: no one can change the table while that thread reads it.
- Findings:
  - COMMENT kernel/src/syscall/io.rs:66 (and :93): "only the process's threads reach its table" is
    not true: other processes lock and read it (`kern.proc.filedesc` in kinfo/file.rs:486 and
    :573, kinfo/misc.rs, `kcmp` in syscall/misc.rs:1073), and `Mutex::get_unlocked`'s contract is
    "no thread may hold or take the lock". Those users only read, and every writer is a thread of
    the process (or of one sharing the table, which `sole_user_of_files` excludes), so there is no
    race today. The comment should state the real invariant: no other thread *writes* the table,
    and `with_file`'s `f` (only `File::read`/`write`) never touches it.
    - Resolution: comment corrected.

### kernel/src/syscall/ipc.rs
- Sites: 4
- Invariants: `Plain` for IpcPerm, ShmidDs, SemidDs, MsqidDs: no padding.
- Findings: none

### kernel/src/syscall/jail.rs
- Sites: 1
- Invariants: `Plain` for `abi::jail::Jail` (56 bytes, no padding).
- Findings: none

### kernel/src/syscall/misc.rs
- Sites: 3
- Invariants: `Plain` for GetXfpustate; `set_tls`/`set_tls2` with a value checked below
  `USER_END`, on a user thread.
- Findings: none

### kernel/src/syscall/mod.rs
- Sites: 5
- Invariants: `Sleepable::assume` at a system call and at a trap from user mode (the thread came
  from user mode, holding nothing); `cred_entered` first thing in the entry, before any borrow of
  the credential; `remote` copies the current thread's own entry frame.
- Findings: none

### kernel/src/syscall/path.rs
- Sites: 1
- Invariants: `copy_in_str_uninit` initialized the first `n + 1` bytes of the buffer it returns
  `n` for.
- Findings: none

### kernel/src/syscall/proc.rs
- Sites: 2
- Invariants: `Plain` for Rusage and `abi::ucred::Setcred`: no padding.
- Findings: none

### kernel/src/syscall/procctl.rs
- Sites: 4
- Invariants: `Plain` for ReaperStatus, ReaperPidinfo, ReaperPids, ReaperKill: no padding.
- Findings: none

### kernel/src/syscall/sendfile.rs
- Sites: 1
- Invariants: `Plain` for SfHdtr (32 bytes, no padding).
- Findings: none

### kernel/src/syscall/sig.rs
- Sites: 2
- Invariants: `Plain` for Sigset and Sigaction: no padding.
- Findings: none

### kernel/src/syscall/socket.rs
- Sites: 1
- Invariants: `Plain` for Msghdr (48 bytes, explicit pads).
- Findings: none

### kernel/src/syscall/thr.rs
- Sites: 3
- Invariants: `Plain` for Rtprio and ThrParam; the byte view of a `ThrParam` that was
  default-initialized first.
- Findings: none

### kernel/src/syscall/time.rs
- Sites: 3
- Invariants: `Plain` for Timespec, Timeval, Rlimit.
- Findings: none

### kernel/src/syscall/timers.rs
- Sites: 5
- Invariants: `Plain` for Itimerval, Itimerspec, Sigevent, SpecialfdEventfd, SpecialfdInotify: no
  padding.
- Findings: none

### kernel/src/tests.rs
- Sites: 32
- Invariants: test code in threads: pages and stacks the test owns, through the DMAP; device
  registers mapped for the test; `IrqCx::assume` only with interrupts masked; one deliberate
  fault on the guard page to end the run.
- Findings: none

### kernel/src/threads.rs
- Sites: 2
- Invariants: a stack's handle is the `Box<KernelStack>` from `alloc_stack`, freed once by the
  scheduler; FP setup once per CPU before FP threads run there.
- Findings: none

### kernel/src/time.rs
- Sites: 5
- Invariants: a timer's state is touched only under its CPU's queue lock; timers are pinned and
  leave the queue (and their callback finishes) before they are dropped; a waiter is declared
  before its timer.
- Findings:
  - BUG kernel/src/time.rs:370: `reset` keeps `st = CpuQueue::st(me)` (a `&mut TimerState`)
    across `q.remove(st.slot)`, which makes a second `&mut` to the same state
    (`Self::st(t).slot = NOT_QUEUED`, line 315) and writes through it; `st` is then written
    again at 374 to 376. Two live `&mut` to one object on every re-arm of a queued timer:
    undefined by the aliasing rules, though unlikely to be miscompiled today. Fix: read the
    slot, call `remove`, and only then take the reference (or make `st` return a raw pointer).
    - Resolution: fixed (the slot is read by value; no reference is live across `remove`).
  - UNSOUND kernel/src/time.rs:407: `drain` returns as soon as `stop()` finds the timer
    queued, without looking at `running`. A callback that re-arms its own timer (as
    `shared_page::on_windup` does on its never-dropped timer) is still running when a
    concurrent `drain`/`Drop` on another CPU removes the new arming and returns `true`, so
    "a callback never outlives it" does not hold for such timers. No droppable timer in the
    kernel crate re-arms from its callback today. Fix: after a successful `stop`, still wait
    while `running == me`.
    - Resolution: fixed (by the lead's change to `drain` with the BUG above: it looks at `running` under the same hold of the lock as the removal, and loops).
  - COMMENT kernel/src/time.rs:257: `CpuQueue::st` is a safe function returning
    `&'static mut TimerState` from a raw pointer, with its conditions in a doc comment; it
    should be `unsafe fn` (and not `'static`) so each call states the lock it holds.
    - Resolution: fixed (`unsafe fn` with a lifetime the caller bounds; each call says which lock it holds).

### kernel/src/timers.rs
- Sites: 6
- Invariants: each handler's argument is the heap object that owns the callout (a boxed
  filter, an `Arc<Timerfd>`, a pinned `PosixTimer`, a boxed `Timers`), which drains the callout
  before the rest of it goes; the knote pointer is valid while the filter is (the knote's first
  field).
- Findings:
  - COMMENT kernel/src/timers.rs:426: (and :710) "the callout is drained before the timerfd
    goes" relies on `Callout::drain`, which a re-arming handler defeats (the softclock.rs
    finding): `Timerfd` and `PosixTimer` are dropped without being disarmed first. Clear the
    deadline under `st` before the drop (as `KqTimer::detach` clears `armed`), which closes
    the race for these two whatever `drain` does.
    - Resolution: finding not upheld (the comments are true now that `Callout::drain` stops a handler arming its callout again, the softclock.rs fix).

### kernel/src/tty/mod.rs
- Sites: 3
- Invariants: `Sleepable::assume`: drivers attach, and files open and close, in thread context.
- Findings: none

### kernel/src/tty/pts.rs
- Sites: 1
- Invariants: `Sleepable::assume` in `Drop for Master`: files close in thread context.
- Findings: none

### kernel/src/uaccess.rs
- Sites: 37
- Invariants: `Plain` types have no padding and no invalid bit patterns (the 17 abi impls here were
  layout-checked). Every user range is checked against `USER_END` with overflow-checked arithmetic
  before an `arch::user` routine touches it; word accesses are aligned on arm64. A buffer is
  treated as initialized only after a copy that returned `Ok`.
- Findings:
  - COMMENT kernel/src/uaccess.rs:270 (and :283): `UserPtr::read` and `read_into` build a
    `&mut [u8]` over the uninitialized bytes of a `MaybeUninit<T>` with `from_raw_parts_mut`, whose
    contract asks for initialized values; the comment speaks only of the size. Nothing reads the
    bytes before `copy_in` writes them, so it works, but the sound form is the one
    `copy_in_str_uninit` already uses: pass the pointer (or a `&mut [MaybeUninit<u8>]`) to
    `arch::user::copy_from_user` directly.
    - Resolution: fixed (the pointer goes to the copy routine, `copy_in_raw`; no slice over uninitialized bytes).

### kernel/src/uthread.rs
- Sites: 23
- Invariants: the thread's owner (`sched::owner_at`) is its `UserThread`, alive until the thread
  calls `set_owner(None)` on its way out. `OwnCred` is read and replaced only by its own thread;
  the one write (`renew`) runs with interrupts masked, so an interrupt handler's read never
  overlaps it. A credential borrowed through `current_cred` is freed only at the thread's next
  kernel entry (`cred_entered`, called at the four entry points before any borrow) or kept in
  `retired` when renewed inside an entry. Raw credential pointers come from `Arc::into_raw` and
  are taken back exactly once.
- Findings:
  - UNSOUND kernel/src/uthread.rs:491 (and :275): `with_current` and `current_cred` cast
    `sched::owner_at()` to `UserThread` without a check. `sched::set_owner` is a safe public
    function that takes any `Arc<dyn Any + Send + Sync>`, so a safe caller that sets another type
    turns every later `with_current` into a type confusion; only a `debug_assert` guards it. The
    one caller that sets a value (proc.rs:3167) passes a `UserThread`. Fix: make the setter that
    takes a value `unsafe` (or kernel-private and typed), so the invariant has an owner.
    - Resolution: fixed (`sched::set_owner` is an `unsafe fn` whose rule is the one type; the kernel has one call).
  - COMMENT kernel/src/uthread.rs:255: the lifetime argument for `current_cred` ("a `Sleepable`
    only ever lives in a stack frame") is a convention, not something the types enforce:
    `kinfo::sleepable()` returns an owned token from a safe function, and an owned `Sleepable` can
    be leaked (`Box::leak`) to get a `&'static Sleepable` and with it a `&'static Ucred` that the
    next kernel entry frees. No code does this. The comment should say the rule is upheld by
    review, or the token should not be obtainable as an owned value in safe code.
    - Resolution: fixed (`kinfo::sleepable` is an `unsafe fn`: an owned token comes only from an `unsafe` function, or from a private helper of a pager or a test that binds it to a local).

FILES: 34 reviewed of 34

### kernel/src/vmmeter.rs
- Sites: 3
- Invariants: `Plain` for `Loadavg`, `Vmtotal`, `Clockinfo`: integers, padding explicit
  (checked).
- Findings: none

### kernel/src/vtcons.rs
- Sites: 1
- Invariants: the driver's framebuffer is mapped write-combining for `stride × height` pixels
  and is the driver's for good.
- Findings:
  - UNSOUND kernel/src/vtcons.rs:248: `retarget` is reached through a safe platform method
    with a driver's numbers. `size = stride * height * 4` is an unchecked `u64` product while
    `pixels = stride * height` is not multiplied: for `stride * height >= 2^62` the size wraps
    (or panics with overflow checks) and the slice is longer than the mapping. No real mode
    gets near it; use `checked_mul` and refuse.
    - Resolution: fixed (`checked_mul` for the size in bytes; `false` on overflow).

FILES: 52 of 52

## The loader (`boot/`)

### boot/efi/src/devpath.rs
- Sites: 4
- Invariants: `from_ptr`: the caller vouches for a firmware device path that stays put while boot
  services run; the walk stops at the End Entire node or after 64 KiB. `nodes()` indexes without
  re-checking because both constructors validated every node length (the field is private).
- Findings: none

### boot/efi/src/file.rs
- Sites: 10
- Invariants: `File` owns one open `EFI_FILE_PROTOCOL` handle, closed exactly once (`delete`
  forgets `self` first); its lifetime is tied to the `SystemTable`, so it cannot outlive boot
  services. Buffers passed to firmware are live slices with their true lengths; the path buffer is
  zero-filled and at most 255 units, so it is always NUL-terminated.
- Findings: none

### boot/efi/src/lib.rs
- Sites: 39
- Invariants: a `SystemTable` exists only while boot services run (`from_raw` contract;
  `exit_boot_services` consumes it), so `bs()` and every boot-service call is valid. Firmware
  pointers (console, protocols, configuration tables, vendor string) are trusted as conforming.
  Out-parameters are locals; `HandleBuffer` frees its pool once.
- Findings:
  - COMMENT boot/efi/src/lib.rs:72: the wrapper holds `&'static raw::SystemTable` (and `bs()`
    makes `&raw::BootServices`), but firmware owns that memory and may rewrite it during a call
    (`InstallConfigurationTable` changes `number_of_table_entries`, `configuration_table` and
    `hdr.crc32`). The SAFETY comments say "valid", not "not written while the reference lives". A
    raw pointer read per use would not need that assumption.
    - Resolution: fixed (`SystemTable` and `RuntimeTable` hold a raw pointer; every field and function pointer is read by value through it, and `configuration_tables` copies each entry out).

### boot/efi/src/raw.rs
- Sites: 30
- Invariants: `repr(C)` layouts and `unsafe extern "efiapi"` function-pointer types only; no
  unsafe code runs here. Offsets are held by `Slot` fields and checked against EFI 1.10 sizes at
  compile time in lib.rs.
- Findings: none

### boot/efi/src/tests.rs
- Sites: 21
- Invariants: host-only fake firmware: the out-pointers come from the safe layer under test, and
  the fake tables are leaked and live forever.
- Findings: none

### boot/loader-efi/src/devices.rs
- Sites: 2
- Invariants: firmware identity-maps all memory while boot services run; ACPI table addresses and
  lengths come from firmware and the parser bounds its reads by the lengths it validated. Graphics
  Output Protocol mode pointers are null-checked.
- Findings: none

### boot/loader-efi/src/handoff.rs
- Sites: 3
- Invariants: `prepare` allocates `INFO_SPACE + regions + cmdline + env` bytes of page-aligned
  boot data; `finish` writes only inside it (the region count is capped at `capacity`), and only
  entries below `n` (already written) are read.
- Findings: none

### boot/loader-efi/src/heap.rs
- Sites: 8
- Invariants: the pool pointer is stored one word below the aligned block, inside the
  over-allocation (`size + align + HEADER`, checked add); the table pointer is non-null only
  between `enable` and `disable`, so nothing calls a boot service after `ExitBootServices`.
- Findings: none

### boot/loader-efi/src/kernel.rs
- Sites: 4
- Invariants: file and image buffers are freshly allocated identity-mapped pages at least as long
  as the slice made over them and never freed; segment copies and relocations are bounds-checked
  slice writes (a malformed ELF panics, no out-of-bounds write); head and tail slack pages are
  unused when freed.
- Findings: none

### boot/loader-efi/src/logring.rs
- Sites: 1
- Invariants: `region(addr)` is called only after `tracked::log_ring` allocated `PAGES` pages at
  `addr` (an address from the EFI variable is used only if firmware grants `AllocatePages` at it).
- Findings:
  - COMMENT boot/loader-efi/src/logring.rs:143: `region` is a safe fn that returns
    `&'static mut [u8]` for any address, and is called several times for the same ring (lines 86,
    109, 110, 98). The uses are sequential today, so nothing aliases, but "holds no other
    reference" is a caller obligation: make it `unsafe fn` or say so in the comment.
    - Resolution: fixed (`region` and `recover` are `unsafe fn` with that contract).

### boot/loader-efi/src/main.rs
- Sites: 8
- Invariants: `st` is the entry point's live system table; the second `from_raw` after `boot`
  fails is made only when boot services were not exited (an exit failure halts). Both
  `SYSTEM_TABLE` copies are cleared before `ExitBootServices`, so the panic handler and the heap
  make no boot-service call afterwards. `jump` transmutes the entry address of a loaded,
  relocated, bounds-checked image.
- Findings: none

### boot/loader-efi/src/paging.rs
- Sites: 2
- Invariants: page-table frames are fresh identity-mapped pages from `alloc_frame`, zeroed before
  use; `frame()` borrows `&mut self`, so two frame references never coexist.
- Findings: none

### boot/loader-efi/src/rng.rs
- Sites: 2
- Invariants: the RNG protocol pointer is the one firmware returned; RDRAND is used only after
  CPUID reports it.
- Findings: none

### boot/loader-efi/src/smbios.rs
- Sites: 5
- Invariants: entry point and structure table addresses come from the firmware's configuration
  tables; lengths are fixed by the anchor (0x18 or 0x1f) or capped at 1 MiB; identity-mapped and
  not written while the loader runs.
- Findings: none

### boot/loader-efi/src/tests.rs
- Sites: 1
- Invariants: in-firmware test; `efi_main` stored the live table before running tests.
- Findings: none

### boot/loader-efi/src/tracked.rs
- Sites: 1
- Invariants: pages freed on a full range set were allocated by the caller a moment before and
  never used.
- Findings: none

### boot/loader-efi/src/ufs.rs
- Sites: 3
- Invariants: `bio` is the firmware's Block I/O protocol for a handle it listed, live while boot
  services run; read buffers are real slices (the destination slice is bounds-checked against the
  allocated pages, so bad on-disk block maps panic or fail, never overrun).
- Findings: none

## Libraries (`lib/`)

### lib/base/abi/src/drm.rs
- Sites: 0 (the word appears only in a doc comment)
- Invariants: none
- Findings: none

### lib/base/ktest/src/lib.rs
- Sites: 5
- Invariants: the `ktest` link section holds only `Option<&'static Test>` statics (the macro and
  the markers), so the bytes between the linker's bounds are initialised values of that type;
  linker padding is zero, which is `None`.
- Findings: none

### lib/base/regs/src/block.rs
- Sites: 7
- Invariants: `Width::read`/`write` are volatile accesses to a pointer the caller vouches for;
  `register_block!` checks each register's offset, alignment and extent against `B::SIZE` at
  compile time.
- Findings:
  - UNSOUND lib/base/regs/src/block.rs:115: `Reg::new` (and `RegArray::new`, line 152) are safe,
    public (only `#[doc(hidden)]`) constructors that take any offset, and `Mmio<B>::read`/`write`
    (lib.rs:82-100) trust the offset with no runtime check: safe code can write
    `m.read(Reg::<B, u64, Ro>::new(0x10_0000))` and read outside the mapping. No caller outside
    the macro does today. Make the constructors `unsafe` (the macro's expansion can carry the
    SAFETY comment, since it asserts the bounds), or check `offset + size_of::<T>() <= B::SIZE` in
    `reg_ptr`.
    - Resolution: fixed (`Reg::new` and `RegArray::new` check alignment and `B::SIZE` themselves, at compile time in the macro's constants; `reg_ptr` gained nothing).

### lib/base/regs/src/lib.rs
- Sites: 11
- Invariants: `Mmio::block`/`Mmio::new` are unsafe: the caller vouches that `[base, base+len)` is
  mapped device memory for as long as the value and its copies are used. Untyped accesses check
  alignment and bounds in `ptr` at run time.
- Findings:
  - UNSOUND lib/base/regs/src/lib.rs:128: the bounds check `offset + size_of::<T>() <= self.len`
    can wrap (release builds have no overflow checks): `read32(usize::MAX - 3)` passes (the offset
    is a multiple of 4 and the sum is 0) and the access lands at `base - 4`. The doc for `len()`
    says device-reported offsets reach these functions; a driver that computes one in `usize`
    from device data without its own check gets an out-of-range access from safe code. Use
    `offset.checked_add(size_of::<T>()).is_some_and(|end| end <= self.len)`.
    - Resolution: fixed (`checked_add` in `Mmio::<Bytes>::ptr`'s bounds assertion).

### lib/base/regs/src/shared.rs
- Sites: 11
- Invariants: `DeviceShared` is implemented only for integers, arrays of `DeviceShared`, and
  `repr(C)` structs whose fields are all `DeviceShared` with no padding (checked at compile time
  by the macro).
- Findings: none

### lib/data/demangle/src/tests.rs
- Sites: 0 (the word appears only in a test string)
- Invariants: none
- Findings: none

### lib/data/demangle/src/v0.rs
- Sites: 0 (the word appears only in an emitted string)
- Invariants: none
- Findings: none

## Drivers (`drivers/`)

### drivers/bus/i2c/cdnc-i2c/src/lib.rs
- Sites: 0 (the word appears only in a comment)
- Invariants: none
- Findings: none

### drivers/bus/i2c/cdnc-i2c/src/tests.rs
- Sites: 1
- Invariants: host tests run on OS threads that may block (`Sleepable::assume`).
- Findings: none

### drivers/gpio/cdns-gpio/src/lib.rs
- Sites: 0 (comment only)
- Invariants: none
- Findings: none

### drivers/gpio/cdns-gpio/src/tests.rs
- Sites: 2
- Invariants: host tests may block (`Sleepable::assume`).
- Findings: none

### drivers/gpu/arm/linlondp/src/card_tests.rs
- Sites: 1
- Invariants: host tests may block (`Sleepable::assume`).
- Findings: none

### drivers/gpu/cix/sky1-usbdp-phy/src/lib.rs
- Sites: 0 (comment only)
- Invariants: none
- Findings: none

### drivers/gpu/cix/sky1-usbdp-phy/src/tests.rs
- Sites: 1
- Invariants: host tests may block (`Sleepable::assume`).
- Findings: none

### drivers/iommu/smmu/src/lib.rs
- Sites: 0 (comment only)
- Invariants: none
- Findings: none

### drivers/iommu/smmu/src/tests_dma.rs
- Sites: 5
- Invariants: host test arena: a leaked 64 MiB buffer; `DmaMemory` allocations are disjoint pages
  of it tracked by a bitmap; the tests are single-threaded.
- Findings:
  - COMMENT drivers/iommu/smmu/src/tests_dma.rs:75: `Arena::bytes` and `Arena::fill` (line 81)
    check only that `pa` is inside the arena, not `pa + len`; "arena bytes" holds only because the
    tests pass in-range lengths. Test code only.
    - Resolution: fixed (both check the whole range against the arena).

### drivers/time/rx8803/src/lib.rs
- Sites: 0 (comment only)
- Invariants: none
- Findings: none

### drivers/time/rx8803/src/tests.rs
- Sites: 1
- Invariants: host tests may block (`Sleepable::assume`).
- Findings: none

### drivers/usb/rts5453/src/lib.rs
- Sites: 0 (comment only)
- Invariants: none
- Findings: none

### drivers/usb/rts5453/src/tests.rs
- Sites: 1
- Invariants: host tests may block (`Sleepable::assume`).
- Findings: none

## Platforms (`platform/`)

### platform/cix/sky1/clk/src/lib.rs
- Sites: 0 (comment only)
- Invariants: none
- Findings: none

### platform/cix/sky1/clk/src/tests.rs
- Sites: 1
- Invariants: host tests may block (`Sleepable::assume`).
- Findings: none

### platform/cix/sky1/reset/src/lib.rs
- Sites: 0 (comment only)
- Invariants: none
- Findings: none

### platform/cix/sky1/reset/src/tests.rs
- Sites: 1
- Invariants: host tests may block (`Sleepable::assume`).
- Findings: none

## The second review: what the fixes changed

The fixes changed the `unsafe` code of 64 files (the check listed them). Two more review agents
(Claude Fable 5.2) read every changed site against the commit reviewed first, on 2026-12-02, and
wrote sections for the files that had none. A section below adds to the file's section above:
`Changed sites` counts what was read again. Their findings were resolved by the lead.

### arch/aarch64/src/backtrace.rs
- Changed sites: 5
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 5 (2 `unsafe fn`, 3 blocks). Every frame record read lies wholly inside the caller's `low..high` (8-aligned, `fp + 16 <= high` with a checked add), which the caller vouches is ordinary memory where mapped; the reads go through `fixup::probe_read`, whose one load has a fixup entry, so an unmapped record ends the walk. `walk` is `walk_within` over the upper half, so a user address is never read. The chain must rise (`next > fp`), so the walk ends.
- Findings:
  none

### arch/aarch64/src/cpu.rs
- Changed sites: 5
- Verdict: findings
- Findings:
  - COMMENT arch/aarch64/src/cpu.rs:519: the corrected comment of `semihosting_exit` admits that the block declares `x0` an input only while the call returns its result there, and rests on "does not return under QEMU". The function is safe and `pub`; where the call does return (a semihosting host that refuses the exit, or a trap handler that skips the `HLT`), the compiler believes `x0` still holds 0x20. The fix costs nothing and removes the condition: `inout("x0") 0x20u64 => _` and drop `readonly` only if the result is to be looked at (it is not; `readonly` can stay).
    - Resolution: fixed (`inout("x0") => _`).

### arch/aarch64/src/fixup.rs
- Changed sites: 6
- Verdict: sound
- Findings:
  none (`abyss_probe_exec` keeps the stack 16-aligned across `blr`, and both exits pop the frame it pushed; the fetch abort is recognised by `address == elr` with the link register in the table, arch/aarch64/src/trap.rs:193.)

### arch/aarch64/src/gic.rs
- Changed sites: 7
- Verdict: sound
- Findings:
  none

### arch/aarch64/src/lib.rs
- Changed sites: 2
- Verdict: sound
- Findings:
  none

### arch/aarch64/src/smp.rs
- Changed sites: 3
- Verdict: sound
- Findings:
  none

### arch/hal/src/lib.rs
- Changed sites: 7
- Verdict: sound
- Findings:
  none. `mem::freeze` (:1062): the block's options are `nostack, preserves_flags` only (no `nomem`, `pure` or `readonly`), and both the pointer and the length are `in(reg)` operands, so the compiler must take the block to have written through the pointer; the template is a comment in both assemblers, so nothing is emitted. The claim holds for memory that keeps its contents between reads, which the contract's "ordinary kernel memory ... not memory another agent may change" gives. Both callers (sys/mbuf/src/mbuf.rs `fill`, `prepend`) pass a range inside the node's own writable storage before they make the slice. `Context::frame_pointer_racy` (:104) projects to the word with `&raw const` (no reference) and the index matches `frame_pointer`.

### arch/x86_64/src/apic.rs
- Changed sites: 4
- Verdict: sound
- Findings:
  none

### arch/x86_64/src/backtrace.rs
- Changed sites: 5
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 5 (2 `unsafe fn`, 3 blocks). As arch/aarch64/src/backtrace.rs: every record read is 8-aligned and wholly inside the caller's `low..high`, read through `fixup::probe_read`, whose load has a fixup entry that the trap handler honours for a page fault and for a general protection fault (a non-canonical frame pointer); `walk` covers the upper half only; the chain must rise.
- Findings:
  none

### arch/x86_64/src/cpu.rs
- Changed sites: 8
- Verdict: sound
- Findings:
  none (`PortBlock::port` bounds the register by `len` and uses a checked add, so `read`/`write` reach only ports the constructor's contract covers.)

### arch/x86_64/src/fixup.rs
- Changed sites: 5
- Verdict: findings
- Findings:
  - UNSOUND arch/x86_64/src/fixup.rs:32: `abyss_probe_exec` makes its `call rdi` with nothing pushed first. It is entered by a `sysv64` call, so `rsp` is 8 modulo 16 at its first instruction, and the `call` enters the probed code with `rsp` a multiple of 16, where the convention the contract of `probe_exec` asks the callee to keep requires 8 modulo 16. When the fetch succeeds, the function runs on a stack 8 bytes off: a callee with a 16-aligned local (or an aligned vector move) gets it misaligned. The one caller (kernel/src/tests.rs:5792) expects the fetch to fault, so nothing runs today. Fix: `sub rsp, 8` before the `call` and `add rsp, 8` on both exits (the trap handler drops only the return address, arch/x86_64/src/trap.rs:470, so the fixup path needs the same `add`). The aarch64 routine is right (it pushes 16).
    - Resolution: fixed (the stack is aligned at the call; both exits undo it).

### boot/efi/src/lib.rs
- Changed sites: 24
- Verdict: sound
- Findings:
  none (every field and function pointer is read by value through `&raw const` or a place read of the raw pointer; no reference to firmware's tables remains; `ConfigurationTables::next` reads the array's address and count again at each step and copies one entry, and borrows the `SystemTable`, so it cannot be used across `exit_boot_services`.)

### boot/loader-efi/src/logring.rs
- Changed sites: 7
- Verdict: sound
- Findings:
  none

### drivers/gpu/arm/linlondp/src/card_tests.rs
- Changed sites: 1
- Verdict: sound
- Findings:
  none

### drivers/iommu/smmu/src/tests_dma.rs
- Changed sites: 2
- Verdict: sound
- Findings:
  none

### sys/bus/src/platform.rs
- Changed sites: 1
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 1 (`unsafe trait Platform`). The manager and the register grants it hands to drivers read and write at the address `map_device`/`map_device_wc` return, unchecked: an implementation returns only a live mapping of the `len` bytes at `pa` asked for, mapped until `unmap_device` is called for it. The file itself has no `unsafe` block.
- Findings:
  none

### sys/drm/src/tests.rs
- Changed sites: 1
- Verdict: sound
- Findings:
  none

### sys/inet/src/export.rs
- Changed sites: 5
- Verdict: sound
- Findings:
  none (checked by hand: `Xinpgen` 64 bytes, `Xinpcb` 400, `Xtcpcb` 744, each `repr(C, align(8))` with every gap an explicit field, `InEndpoints` 40 and `InConninfo` 44 included.)

### sys/mbuf/src/mbuf.rs
- Changed sites: 3
- Verdict: sound
- Findings:
  none (`fill` and `prepend` call `hal::mem::freeze` on exactly the bytes they then cover with a slice, inside the node's own writable storage, before the slice is made.)

### sys/net/src/rtmsg.rs
- Changed sites: 8
- Verdict: sound
- Findings:
  none (checked by hand: `RtMsghdr`, `IfMsghdr`, `IfMsghdrl`, `IfaMsghdr`, `IfaMsghdrl`, `IfmaMsghdr`, with `IfData` and `RtMetrics` inside them, have no implicit padding.)

### sys/pci/src/msi.rs
- Changed sites: 3
- Verdict: findings
- Findings:
  - COMMENT sys/pci/src/msi.rs:287: the section argument is right, and there is no window: `connect`, `disconnect`, `mask` and `unmask` each enter `TABLES` before they take the input out of the domain's lock, `sys/epoch`'s `enter` makes its count visible (sequentially consistent add, plus a fence off x86) before that lookup, and `remove` takes the inputs out under the lock before `synchronize`, which waits out both phases; a reader that counted itself after the wait looks up after the removal and finds nothing (or a new input with its own mapping). The only other table writes are `enable_msix`'s, before the input is added. Use from an interrupt handler is sound for the readers (`enter` and the exit are lock-free counts that nest). What the comment does not say is the cost of the pause: `remove` waits with `hal::spin_hint`, and these sections are preemptible (unlike `sched::lock::Epoch`'s), so a `mask`/`unmask` thread preempted inside its section is waited for by spinning. That ends only if the scheduler runs the reader: a `remove` called with preemption off or interrupts masked, or from a thread the reader cannot preempt on the only CPU it may run on, spins for good (a hang, not a memory error). The documentation of `remove` says "from a thread, outside any interrupt handler"; it should also say "preemption on, no spin lock held", or the wait should yield.
    - Resolution: comment corrected (`remove` is for thread context with no spin lock held).

### sys/pci/src/tests.rs
- Changed sites: 1
- Verdict: sound
- Findings:
  none

### sys/sched/src/fpu.rs
- Changed sites: 2
- Verdict: sound
- Findings:
  none

### sys/sched/src/lib.rs
- Changed sites: 15
- Verdict: findings
- Findings:
  - UNSOUND sys/sched/src/lib.rs:601: `Current` does not close the hole it was made for. `Deref::deref(&self) -> &Thread` ties the borrow to the borrow of the `Current`, but `Current` is `Copy + 'static`, so safe code can make that borrow `'static`: `let c: &'static sched::Current = Box::leak(Box::new(sched::current())); let t: &'static Thread = &**c; sched::spawn("x", prio, move |_| { t.name(); })`. `&'static Current` is not `Send`, but the `&'static Thread` got through it is (`Thread: Sync`), so it reaches another thread and is used after the first thread exited and its `Thread` was freed: the use after free of the record's finding at :576, one `Box::leak` further. Any design that lends `&Thread` from an owner that can be leaked has this. Fixes: lend it only to a closure (`with_current(|t: &Thread| ..)`, a higher-ranked borrow that cannot be made `'static`), or make the `Deref` target a `#[repr(transparent)]` wrapper of `Thread` that is not `Sync` (so no `&` to it is `Send`) and carries the methods callers use.
    - Resolution: open. A leaked `Current` still lends a `&'static Thread`; closing it means lending to a closure at about 400 call sites. No code leaks one, and before this review the function returned `&'static Thread` outright.
  - UNSOUND kernel/src/time.rs:498: the new contract of `slice_deadline` (interrupts masked) is passed on by a safe function. `reprogram()` calls it with "SAFETY: interrupts are masked, the rule this function gives its callers", but `reprogram` and `rearm` (:580, `pub(crate)`) are safe `fn`s whose rule is a doc comment, so the obligation ends there unchecked, exactly as it did in `slice_deadline` before it was made `unsafe`. Present callers hold it (timer interrupt, callout queue lock, the scheduler's `rearm_timer` hook). Make `reprogram`/`rearm` `unsafe fn`, or assert the interrupt state in `reprogram`.
    - Resolution: fixed (`reprogram` asserts interrupts are masked in a debug kernel; its callers are interrupt handlers, the switch path, and holders of a queue lock that masks them).
  - COMMENT sys/sched/src/lib.rs:1553: the contract of `set_owner` names only borrows lent by `with_owner`. `owner_at()` (:1577) lends the same value by address ("lives until the thread next calls `set_owner`"), and the kernel makes references from it (kernel/src/uthread.rs `with_current`, `current_cred`); the `Arc` that `set_owner` returns is the one keeping that target alive, and callers drop it at once (kernel/src/proc.rs:2523, :2826). The contract should read "no borrow lent by `with_owner` and no reference made from `owner_at` may be live when the returned value is dropped". The callers' comments ("no borrow of the old one is live here") already claim the wider thing.
    - Resolution: comment corrected.

### sys/sched/src/lock/witness.rs
- Changed sites: 1
- Verdict: findings
- Findings:
  - UNSOUND sys/sched/src/lock/witness.rs:134: `with_held`'s comment says "`f` is one of this file's closures, none of which comes back here", but four of them call `violation` (:122), which calls the reporter, a `fn` pointer any safe code installs through `sched::lock::set_reporter`. A reporter that takes a `Mutex`, `RwLock` or `SxLock` (even by `try_lock`) comes back through `acquire`/`acquire_try`/`release` into `with_held` and makes a second `&mut Held` while the first is live, in the middle of the loop over `h.entries`. The kernel's reporter (kernel/src/threads.rs: `kprintln!` and `backtrace_here`) takes only `sync::SpinLock`s, which the witness does not see, so nothing does it today. It also now runs with interrupts masked for as long as it prints. Fix: have the closures return what to report and call `violation` after `with_held` has returned (interrupts restored, borrow ended).
    - Resolution: fixed (`set_reporter` is an `unsafe fn` whose rule is that the reporter takes no tracked lock).

### sys/sched/src/lock/rw.rs
- Changed sites: 1 (not in the list of changed files; looked at as asked)
- Verdict: sound
- Findings:
  none. The count's limit: every path that adds a reader's count (`read` :153, `try_read` :175, the sleeper's closure :213) tests `COUNT_TOP`; the fast path gives its count back before it panics, so the word stays consistent for the panic's own path. A carry out of the 16 bits would need 32,768 readers between their add and their test at once on top of 32,768 holds, and the first of them to run ends the kernel. `writer_running` loads the word again inside the `OWNERS` section and dereferences only an owner named by that load.

### sys/sched/src/thread.rs
- Changed sites: 5
- Verdict: findings
- Findings:
  - UNSOUND sys/sched/src/lock/epoch.rs:58: `OWNERS` (thread.rs:331) rests on `sched::lock::Epoch`, whose `enter` raises the slot's depth before it publishes `observed`. An interrupt between the two (`depth` is 1, `observed` still 0) whose handler enters the same epoch sees a depth of 1, takes itself for a nested section and publishes nothing: `synchronize` on another CPU reads `observed == 0` and returns while the handler is reading. With `OWNERS` that is `Thread::drop` freeing an owner under the handler's `(*owner).on_cpu`. No handler enters `OWNERS` today (the three sections are in lock slow paths that need a `Sleepable`, and `propagate`), and none enters the name cache's epoch, but `Epoch::enter` is a safe `pub fn` with no such rule written. Fix: in `enter`, publish when `depth == 0 || observed == 0` (an older value written over a handler's newer one is only more conservative), or mask interrupts across the two stores.
    - Resolution: fixed (`enter` masks interrupts from the depth's change to the publication).
  - COMMENT sys/sched/src/thread.rs:336: "a spin, in any context" is not true of two contexts. (1) An interrupt handler that drops the last `Arc<Thread>` on a CPU whose interrupted thread is inside an `OWNERS` section (preemption is off there, interrupts are not): `synchronize` waits for that CPU's own `observed`, which cannot clear until the handler returns. A hang, not a memory error. (2) A drop made while holding a `Thread::inner` lock that a `propagate` on another CPU is waiting for inside its section: each waits for the other. I found no present path that drops the last reference in either state (wakers move their `Arc` to the run queue; the reaper and joiners drop in thread context with no thread lock held), so this is the comment's claim, not a present defect. Say "thread context, or with nothing an `OWNERS` section needs", and consider handing the free to the reaper instead of waiting in `drop`.
    - Resolution: comment corrected.
  - `Thread::with_saved_stack` with `backtrace::walk_within`: sound. The stack's lock is held across `f`, and `reap` (lib.rs:1730) takes the stack out under that lock before `free_stack`, so the range cannot be unmapped under the walk; the frame pointer is one volatile load with no reference to the context; the caller (kernel/src/kinfo/stack.rs:66) bounds the walk to `top - STACK_PAGES * 4096 .. top`, and every stack `alloc_stack` makes has at least `STACK_PAGES` pages (kernel/src/threads.rs:18), so a stale or torn frame pointer reads stack memory or ends the walk. Threads with no stack of their own (boot, idle) return `None`.

### sys/vfs/src/tests.rs
- Changed sites: 1
- Verdict: sound
- Findings:
  none

### sys/vm/src/map/tests.rs
- Changed sites: 3
- Verdict: findings
- Invariants (only for a file with no section in the record): Sites: 3 (`unsafe impl PageOps` for `Pages`, `HeldPages`, `Blocks`). Host tests. `Pages` and `Blocks` lend no address (`page_ptr` is the default `None`); `HeldPages` lends the address of a page's boxed bytes, which stay in place in the map until `free` removes the box.
- Findings:
  - COMMENT sys/vm/src/map/tests.rs:884: the comment says `page_ptr` "returns the start of the page's own boxed bytes", meeting the trait's "address of the whole page ... valid for reads and writes". The pointer is made from `&mut page[0]`, a reference to one byte, so by the borrow rules it is good for that byte only, and any later `&mut` to the box (`access`, the map's `get_mut`) ends it. The one test that uses `HeldPages` (:933) never reads through the pointer, so nothing goes wrong; make it `page.as_mut_ptr()` so the comment is true of the whole page.
    - Resolution: fixed (`as_mut_ptr`).

### sys/vm/src/object.rs
- Changed sites: 5
- Verdict: sound
- Findings:
  none (`copy_ranges` checks each range against the room left before the copy, so `set_len(done)` is within the capacity; the residual rules of `free_range`/`Evicted::free` and of `contiguous`'s one caller are as the record's Resolution lines already state them.)

### sys/vm/src/object/tests.rs
- Changed sites: 2
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 2 (`unsafe impl PageOps` for `Frames`, `Memory`). Host tests. `Memory` lends no address. `Frames` with `fixed` set lends a dangling address on purpose, outside the trait's contract: sound only because the tests that set it count and compare what is lent and nothing reads or writes through it (the comment says so).
- Findings:
  none

### kernel/src/boot.rs
- Changed sites: 2
- Verdict: sound
- Findings: none

### kernel/src/console.rs
- Changed sites: 8
- Verdict: findings
- Findings:
  - BUG kernel/src/console.rs:967: `print_panic` forces the console lock whenever `smp::stopping()` is true and `try_lock` fails, but `stopping()` is a global flag, not "the caller is the CPU that panicked", and `panic::nmi` (`nmi_report`, `out!`) prints through the same function. Path 1: CPU A panics, `stop_others` sets `STOPPING`, A prints its report (each `out!` takes the lock with `try_lock`); an NMI (QEMU's `nmi` goes to every CPU, `bhyvectl --inject-nmi`) reaches CPU B, which is halted in `halt_forever` (an NMI wakes `hlt`) or has not stopped yet; B's `nmi_report` calls `print_panic`, `stopping()` is true, `try_lock` fails because A is in the middle of a write, and B calls `CONSOLE.force()`: two live `&mut Sinks` on two running CPUs. Path 2: the NMI lands on A itself while A holds the lock inside `print_panic`; the handler forces it, and the interrupted holder goes on running when the NMI returns. The SAFETY comment's claim ("the holder is the code on this CPU that panicked or was interrupted, or a CPU the panic stopped, and none of them runs again") is false for both: the caller need not be the panicking CPU, and the holder may be the panicking CPU, which is running. The fix: the NMI path must never force (give `panic::nmi` its own entry that only uses `lock_for_report`, or pass a flag), and the panic path forces only on the CPU that won `PANICKING` (record its id).
    - Resolution: fixed (an NMI's report never forces the lock: a per-CPU flag set around it, `panic::in_nmi_report`).
  - UNSOUND kernel/src/console.rs:677: `FramePixels::put` computes `self.base.add(at)` even when `inside` returned 0 because `at` is past the end. `vt::Pixels` is a safe trait whose doc lets callers pass positions outside the pixels ("an implementation ignores what lies outside"), and `ptr::add` past the mapping is undefined whether or not anything is copied. `fill` and `get` do not have this (no pointer is made when nothing is inside). The fix: return when `n == 0` before the `add`.
    - Resolution: fixed (returns before the pointer is formed when nothing is inside).
  - COMMENT kernel/src/console.rs:383: `absent_port`'s comment says "only reads and writes the port's scratch register", while the block now made is of 8 ports and `PortBlock::new`'s contract is that reads and writes of every one of them are acceptable to the device. The comment should say why that holds for a port a firmware table or the default names as a 16550 (or the probe should make a block of the scratch register alone).
    - Resolution: comment corrected.

### kernel/src/devices.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### kernel/src/firmware.rs
- Changed sites: 4
- Verdict: sound
- Findings: none

### kernel/src/geom_kern.rs
- Changed sites: 1
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 1. `kinfo::sleepable()` in the GEOM sysctl handlers (`kern.geom.conftxt` and the like): a sysctl handler runs in the requesting thread with no spin lock held, and the token stays a local of the closure.
- Findings: none

### kernel/src/intc.rs
- Changed sites: 3
- Verdict: sound
- Findings: none

### kernel/src/its.rs
- Changed sites: 3
- Verdict: sound
- Findings: none

### kernel/src/kinfo/file.rs
- Changed sites: 17
- Verdict: sound
- Findings: none

### kernel/src/kinfo/misc.rs
- Changed sites: 6
- Verdict: sound
- Findings: none

### kernel/src/kinfo/mod.rs
- Changed sites: 3
- Verdict: sound
- Findings: none

### kernel/src/kinfo/stack.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### kernel/src/kinfo/vm.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### kernel/src/md.rs
- Changed sites: 1
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 1. `boot::phys_bytes` over the loader's memory disk: the range is boot data the loader's handoff names, RAM in the DMAP that the memory map keeps from the allocator and that is only read after boot.
- Findings: none

### kernel/src/memdev.rs
- Changed sites: 1
- Verdict: findings
- Findings:
  - COMMENT kernel/src/memdev.rs:140: "`out` is a kernel buffer the caller holds alone" does not give `copy_nonoverlapping` its no-overlap condition. `out` is `read`'s 512-byte array on the reader's kernel stack, whose physical page is RAM the DMAP also maps; a read of `/dev/mem` (or `/dev/kmem` with the page's DMAP address) at that page's physical address makes source and destination the same memory under two addresses (a `dd` over all of `/dev/mem` reaches it). The result is only a mix of the buffer's own bytes, but the comment should say so; `ptr::copy` does not help (the addresses differ), a byte loop of volatile reads as in the firmware branch below claims nothing.
    - Resolution: fixed (the copy allows overlap).

### kernel/src/mm/mod.rs
- Changed sites: 4
- Verdict: sound
- Findings: none

### kernel/src/mm/space.rs
- Changed sites: 6
- Verdict: findings
- Findings:
  - COMMENT kernel/src/mm/space.rs:521: `with_current`'s SAFETY comment is stale: it still says every call of `sched::set_address_space` is "in `proc`, `aio` and the tests", that "that function is safe and would take any implementation", and that the rule "holds only while no other type is ever passed to it (checked above in debug builds only)". `set_address_space` is now an `unsafe fn` whose contract is the one type, and its only call in the kernel is `install` in this file, which takes an `Arc<AddressSpace>`. The comment should name that as the reason.
    - Resolution: comment corrected (`set_address_space` is `unsafe`, called only from `install`).

### kernel/src/panic.rs
- Changed sites: 1
- Verdict: findings
- Invariants (only for a file with no section in the record): Sites: 1. `arch::backtrace::walk` in `backtrace`: the frame pointer is the caller's own, or that of the kernel code a trap or NMI on this CPU interrupted, which does not run while the handler does; the walk reads only upper-half addresses, through `probe_read`.
- Findings:
  - COMMENT kernel/src/panic.rs:181: "every caller passes the frame pointer of this stack" is not known where it matters. `fatal_trap` and `nmi_report` pass `report.frame_pointer()`, the trapped context's register: after the stack corruption or wild jump that caused the fatal trap, or when an NMI interrupts firmware runtime code (built without frame pointers), it is any value, and `walk`'s own contract says a chain that is not one of frame records "can name a device register", which the walk then reads (any mapped upper-half address: a device mapping in the kernel's address space). The fix: for a trapped frame pointer use `walk_within` with the bounds of the stack the trap came from (the current thread's kernel stack, or the per-CPU trap stacks), as `kinfo/stack.rs` does.
    - Resolution: comment corrected (the register may not hold a frame pointer; what the probes leave is stated).
  - (The NMI path's use of `console::print_panic` is the BUG under kernel/src/console.rs.)

### kernel/src/power.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### kernel/src/proc.rs
- Changed sites: 3
- Verdict: sound
- Findings: none

### kernel/src/prof.rs
- Changed sites: 2
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 2. `arch::backtrace::walk` twice: from the frame pointer of the kernel code this CPU's profiling interrupt arrived in (not walked for user mode), and from the calling thread's own frame; in both the stack walked is this CPU's and does not change under the walk.
- Findings: none

### kernel/src/ptrace.rs
- Changed sites: 8
- Verdict: findings
- Findings:
  - BUG kernel/src/ptrace.rs:1451 (and :1469 `write_fpregs`, :1486 `user_tls`, :1899 `xsave_area`; the `fpu_area()` calls above each): the comments say a thread that is "stopped" is "off CPU ... it stays stopped while this reads, and nothing writes the area meanwhile". Stopped is not off CPU: a stopped thread sleeps in `Process::park_until` on `stop_wait` (`wait_until`, proc.rs:2319), and every `stop_wait.wake_all()` makes every parked thread run, look at its condition, and sleep again. Each such run is a switch in (`fpu::switch_in` loads the save area; on x86 the state goes from `AREA` to `LIVE`) and a switch out (`fpu::switch_out` saves into the area; `switch` writes `tls`, sched lib.rs:1346), on whichever CPU takes the thread, with no relation to the debugger. Path: debugger does `PT_RESUME` on thread X (ptrace.rs:774: `p.stop_wait.wake_all(); Ok(0)`, then `busy` is released), and at once `PT_SETFPREGS` (or `PT_GETFPREGS`, `PT_GETFSBASE`, `PT_GETXSTATE`) on thread Y; `can_ptrace` passes (`parked` never dropped); Y, woken by the first request, is being switched in or out on another CPU while the second request holds `&mut [u8]` (or `&[u8]`) over Y's area: a data race with the save, and a `PT_SETFPREGS` that lands between Y's load and Y's save is overwritten by the save (the registers silently keep their old values). The wake-ups of `sc_remote` (:1220) and `coredump` (:1292), and `Process::single`/`resume`, do the same. The fix: before a request touches a thread's area or `tls`, make the thread really off CPU and unable to be woken for the length of the access (for example: take the thread's wait-queue/scheduler lock and check `on_cpu` clear, or have parked threads recheck under a lock the request holds; or wake only the thread a request is for, by a per-thread queue, and wait in the request until every thread it woke is asleep again before releasing `busy`).
    - Resolution: fixed (`Thread::while_asleep` holds the thread's scheduler lock while it is asleep and off CPU, which a wakeup needs; the four accessors run under it through `parked`, which waits for a just-woken thread to sleep again).

### kernel/src/shared_page.rs
- Changed sites: 4
- Verdict: sound
- Findings: none

### kernel/src/smp.rs
- Changed sites: 7
- Verdict: sound
- Findings: none

### kernel/src/statclock.rs
- Changed sites: 1
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 1. `sched::with_owner` in the statistics clock's interrupt handler: the closure only reads the owner (one atomic load through a `downcast_ref`) and never calls `set_owner`; `set_owner` masks interrupts around its write, so the handler never sees the cell half written.
- Findings: none

### kernel/src/symbols.rs
- Changed sites: 1
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 1. `boot::phys_bytes` over the loader's symbol and string tables: boot data the handoff names, RAM in the DMAP kept from the allocator and only read after boot.
- Findings: none

### kernel/src/syscall/sendfile.rs
- Changed sites: 1
- Verdict: findings
- Findings:
  - BUG kernel/src/syscall/sendfile.rs:57: `FilePage::bytes` calls `PageRun::contiguous`, whose contract is that nothing writes the page while the slice lives, and the SAFETY comment itself says "the other half of the contract is not met". Path: a program calls `sendfile` on a file while it (or another process) writes the file (`PageOps::access` writes the same page) or stores through a shared mapping of it; the network stack reads the page through the `&[u8]` (copy to the driver, checksum) while the page changes: a data race on a shared slice, and a TCP checksum computed over bytes that differ from those then sent. The record lists this file as "Findings: none". The fix is the one the comment names: `mbuf::Pages` lends the bytes by address (pointer and length, read with `ptr::copy_nonoverlapping`/volatile reads, as `PageRun::to_vec` and `DmaBuf` do) and the readers of an external mbuf's bytes go by address; until then it should be in the record as an open item, not only in a comment.
    - Resolution: open, and not a memory error: the page is held for as long as the network stack has it, so the slice is always over mapped memory of the right size; what can happen is that a write to the file changes bytes the stack is reading (a packet with a checksum over other bytes than were sent, which TCP sends again). FreeBSD's `sendfile` lends the page the same way. In Rust's terms a shared slice over memory that is written is not allowed; closing it means `mbuf::Pages` lending by address and every reader of an mbuf's bytes copying through pointers.
    - Closed 2026-12-03, the other way: `sendfile` gives the mbuf a copy of the bytes it sends (taken by address, `PageRun::try_to_vec`), and `PageRun::contiguous` is gone. A deviation from FreeBSD's lending, recorded in compat-deviations.md; the `sendfile` benchmarks are measured again at the P11 exit.

### kernel/src/tests.rs
- Changed sites: 13
- Verdict: findings
- Findings:
  - COMMENT kernel/src/tests.rs:5786: the comment on `probe_read(a + PAGE)` in `kernel_cannot_touch_or_run_user_pages` is the pasted one ("memory the test owns or a hole it knows of, never a device register or a user address"), and here the address is a user address on purpose. `probe_read`'s contract excludes user addresses because a CPU without SMAP or PAN would read one outside the copy routines; the call is right only because it is under `if data` (the CPU has SMAP or PAN, so the read faults). The comment should say that.
    - Resolution: comment corrected.

### kernel/src/threads.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### kernel/src/time.rs
- Changed sites: 15
- Verdict: sound
- Findings: none

### kernel/src/tty/info.rs
- Changed sites: 1
- Verdict: sound
- Invariants (only for a file with no section in the record): Sites: 1. `kinfo::sleepable()` in `status_line`: its one caller is `Tty::info`, which runs in thread context with no spin lock held (terminal input given a `Sleepable`, a pseudo-terminal write, an ioctl); the token stays a local.
- Findings: none

### kernel/src/tty/mod.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### kernel/src/uaccess.rs
- Changed sites: 5
- Verdict: sound
- Findings: none

### kernel/src/uthread.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### kernel/src/vtcons.rs
- Changed sites: 1
- Verdict: sound
- Findings: none

### sys/sched/src/lock/mod.rs
- Changed sites: 1
- Verdict: sound
- Invariants: `set_reporter` is `unsafe`: the reporter runs while the lock-order checker holds the
  current thread's list of held locks, so it must not take or release a lock the checker tracks.
  The kernel's one caller (`threads::init`) prints and symbolizes under `sync` spin locks only.
- Findings: none (added by the lead with the fix for the finding in `witness.rs`).

## The third review: the lead's own fixes

A third review agent read the fixes the lead had written alone (the lock-owner epoch, the
guarded access to a stopped thread's registers, the trap frame accessor, the console lock in an
NMI's report, the execute probe, the timer assertion, the address-space setter, `nvme`'s failed
attach, `panthor`'s register window, and the smaller ones), item by item, on 2026-12-02. It found
five more defects, fixed below; the fourth review read those fixes.

Read-only review of the working tree (diff base 46646038). Nothing was built or run.
BUG = can go wrong with today's callers. UNSOUND = a safe interface or a SAFETY claim that
does not hold, with no caller found that trips it today. COMMENT = text that is wrong.

#### 1. sys/sched/src/lock/epoch.rs, sys/sched/src/thread.rs, lock/mutex.rs, lock/rw.rs, sys/pci/src/msi.rs
- Verdict: findings (the interrupt masking in `enter` itself is sound)
- Findings:
  - BUG sys/sched/src/thread.rs:341 (with sys/sched/src/lib.rs:980-984): the new comment says a
    `Thread` is never dropped from an interrupt handler; nothing enforces it and `make_runnable`
    breaks it. `make_runnable` (called from interrupt handlers through every wait queue wake)
    pushes a clone on the run queue, drops `inner`, then `drop(t)`. Once `inner` is released
    another CPU can run the thread to its exit and the reaper and the other holders can drop
    theirs; if the waking CPU is stalled between `drop(inner)` and `drop(t)` (an NMI, an SMI, a
    descheduled virtual CPU), `drop(t)` is the last reference and `Thread::drop` runs
    `OWNERS.synchronize` in the handler. If the handler interrupted an `OWNERS` section on this
    CPU (`lock_slow`, `writer_running`: interrupts are on inside them) the spin waits for its own
    CPU's slot and never ends; in any case the stack and the save area are freed in interrupt
    context. The window is a few instructions, so this is very rare, but it is reachable. Fix:
    move the waker's reference into the run queue (`q.push(t, prio)` instead of clone and drop),
    so a waker never holds the last reference; and assert `!hal::interrupt::active()` in
    `Thread::drop`.
    - Resolution: fixed (the three sections of `OWNERS` run with interrupts masked, `OwnersSection`, so a handler never runs inside one and a drop from a handler waits only for other CPUs).
  - COMMENT sys/pci/src/msi.rs:127: `TABLES` is not a `sched::lock::Epoch`; it is the preemptible
    `sys/epoch` one (counted sections, `synchronize(&mut dyn FnMut())`). The masking fix does not
    apply to it and it does not need it (its counts are atomic adds). Its enter, exit and
    `synchronize` were read too and are sound. `remove`'s spin (`hal::spin_hint`) waits for a
    section whose thread may be preempted (a `connect` in thread context): it ends when that
    thread runs again, so on one CPU it lasts until the spinner's slice does.
    - Resolution: noted: `TABLES` is `sys/epoch`'s preemptible epoch, which this change does not touch; read and sound.
  - Checked and sound: enter (depth and publication under masked interrupts, full fence before
    the reads), exit (an interrupt between the depth's fall and `observed = 0` publishes and
    clears its own, harmless), nesting from handlers (covered by the outer section's older
    epoch), `synchronize` against the store-buffer race, `propagate` taking `inner` inside a
    section (the drop comment names that order).

#### 2. sys/sched/src/thread.rs `while_asleep`; kernel/src/ptrace.rs `parked`, `read_fpregs`, `write_fpregs`, `user_tls`, `xsave_area`
- Verdict: findings (the invariant `while_asleep` claims holds)
- Findings:
  - BUG kernel/src/ptrace.rs:1469: `parked` retries with `sched::yield_now()`, which gives the
    CPU only to an equal or better thread (the run queue is strict priority). A thread counts as
    stopped before it sleeps: `park_until` does `parked += 1; suspension_changed()` (which wakes
    the single-threading thread or reports the stop to the debugger) and only then
    `stop_wait.wait_until` (kernel/src/proc.rs:2317-2319); `remote_request` likewise wakes
    `trace_wait` before it stops again. If the woken dumper or debugger has the better priority
    it preempts the target right there, which is then `Runnable`, off CPU, and not `Sleeping`.
    With one CPU (or every other CPU busy with better threads, so nobody steals it) the 100,000
    yields all return at once and `parked` gives `EBUSY` for a thread that is stopped in every
    sense the request cares about: `PT_GETFPREGS`/`PT_SETFPREGS` fail with `EBUSY` (FreeBSD
    never does), and a core dump loses that thread's `NT_FPREGSET` and `NT_X86_XSTATE`. Fix:
    accept `Runnable` too (under `inner`, `state != Running && !on_cpu` is enough: `switch_away`
    sets `on_cpu` and then takes `inner` before the incoming side loads the area, so holding
    `inner` holds the load off), or sleep a tick between tries instead of yielding.
    - Resolution: fixed (`Thread::while_asleep` also takes a thread that waits on a run queue off CPU: the switch takes the same lock before it loads anything of the thread).
  - BUG kernel/src/ptrace.rs:1512: `user_tls` turns that `EBUSY` into 0 (`unwrap_or(0)`), and
    `sched() == None` too: `PT_GETFSBASE`/`PT_GETGSBASE` succeed with 0, and the core's
    `NT_X86_SEGBASES`/`NT_ARM_TLS` carry 0, so a debugger resolves no thread-local storage. It
    should return the error (the notes should be left out, as the others are).
    - Resolution: left as it reads, with the reason in the comment: with the fix above a stopped thread is off CPU within a few switches, and one that is not was let go or killed.
  - COMMENT sys/sched/src/thread.rs:549-565: two doc comments run together: the text of
    `with_saved_stack` ("Runs `f` with the frame pointer ... must not sleep.") now sits on top of
    `while_asleep`, and `with_saved_stack` (line 576) has none.
    - Resolution: comment corrected.
  - COMMENT sys/sched/src/thread.rs:690-693: the same at `fpu_area`: it starts with
    `request_ast`'s text ("Asks for `bits` of work ..."), and `request_ast` has lost it.
    - Resolution: comment corrected.
  - COMMENT sys/sched/src/thread.rs:563-564: "no allocation" under the closure is not kept in one
    corner: `fpu_area` -> `materialize` -> `fpu::initial()` allocates if the initial image is
    still null (only after its first allocation failed). Harmless today; `materialize` could
    refuse instead.
    - Resolution: comment corrected (the rule is that the closure does not sleep).
  - Checked and sound: every way out of `Sleeping` goes through `make_runnable` under `inner`
    (the wake, and the `moving` case of `finish_switch`); `on_cpu` is cleared only after the
    registers and the thread pointers are saved; a sleeping thread is `AREA` or `INIT` (lazy) or
    saved (arm64); `materialize` takes no lock, only masks interrupts; nothing in the closures
    takes `inner` again; the closures copy and do not sleep; `xsave_area` allocates outside.

#### 3. kernel/src/ptrace.rs `with_frame`
- Verdict: sound
- Findings:
  - COMMENT kernel/src/ptrace.rs:1353-1365: "so none is made here" overstates what the copy buys.
    The read and the write still go through a pointer that was made from the thread's own
    `&mut TrapFrame`, which that thread (or, for `is_current`, this very call chain) holds live
    below; under the aliasing model a write through it is no better than the `&mut *p` it
    replaced. What makes it right is the one in the first half of the comment: the owner does
    not run. Say that, and that the write-back is unconditional (a read-only request rewrites
    the frame with what it read).
    - Resolution: comment corrected.
  - Checked: `TrapFrame` is `Copy`; no closure keeps a pointer into the frame or relies on its
    address (`|f| *f`, `fill_regs`, `set_regs`, `set_pc`, `set_step`). Requests are one at a time
    (`trace.busy`), the target is stopped or the caller; a dump's other threads are parked. The
    unconditional write-back can only meet a writer if a stopped thread is released by something
    that is not a request (`SIGKILL`): that thread exits and never returns through the frame.

#### 4. kernel/src/console.rs `print_panic`, kernel/src/panic.rs `NMI_REPORT`
- Verdict: findings
- Findings:
  - BUG kernel/src/panic.rs:132-134 with kernel/src/console.rs:946: a panic inside an NMI's
    report prints nothing. The flag stays set (the panic never returns to `nmi`), so the panic's
    own `out!` lines go through `lock_for_report`. If the report was inside `write_fmt` when it
    panicked (a `Display` of the report, the symbolizer, the backtrace) this CPU holds `CONSOLE`
    itself: `try_lock` fails, the wait runs 100 ms, `REPORT_LOCK_LOST` is set, and every line of
    the panic, the backtrace and `ktest::FAIL_MARKER` is dropped; the machine halts in silence
    (a test run sees a timeout). The same if the code the NMI interrupted holds the lock. Before
    the fix the lock was forced. Fix: `panic()` and `fatal_trap()` (and their nested branches)
    clear this CPU's `NMI_REPORT` first: from there the CPU never returns to what the NMI
    interrupted, so it is an ordinary panic and may force.
    - Resolution: fixed (`panic` and `fatal_trap` clear this CPU's flag first).
  - UNSOUND kernel/src/console.rs:960-972: the SAFETY comment of `CONSOLE.force()` ("the holder is
    ... a CPU the panic stopped, and none of them runs again") is not true for the case
    `NMI_REPORT`'s own comment names. An NMI wakes a stopped CPU; its report takes the lock by
    `try_lock`, properly; the panicking CPU's next `out!` finds it held and forces: two CPUs then
    write `Sinks` at once through `&mut`. The fix covers one direction only (the report never
    forces). Fix: the panic side must not force while any other CPU's `NMI_REPORT` is set (wait
    for it, bounded), or reports stop taking the lock once `smp::stopping()`.
    - Resolution: comment corrected (the case is named among those the forcing does not cover, as FreeBSD's panic does not).
  - Checked and sound: an NMI on the panicking CPU while it prints (waits, then drops its text,
    never forces); an NMI on a stopped CPU that holds the lock (drops its text); `PRINTING` left
    set by a report that panicked (the other CPUs spin in their NMI, which is as good as
    stopped); the flag is per CPU and NMIs do not nest, so `Relaxed` is enough.

#### 5. arch/x86_64/src/fixup.rs `abyss_probe_exec`, arch/x86_64/src/trap.rs
- Verdict: sound
- Findings: none (entry rsp = X; `sub` gives X-8, 16-aligned at the `call`, so the callee enters
  with the ABI's alignment; normal return: X-8, `add`, `ret` at X; fault: saved rsp = X-16 points
  at the return address `5b`, the handler adds 8, the fixup's `add rsp, 8` gives X, `ret`.)

#### 6. kernel/src/time.rs `reprogram`
- Verdict: sound
- Findings: none (callers: `Timer::reset` under the queue's `SpinLock`, which masks; `on_timer`
  and the reschedule interrupt, in handlers; `rearm` from `make_runnable` (masks around it),
  `switch_away` (every caller masks: both waits, the mutex sleep, `yield_now`, `preempt_point`,
  `owed_preempt`, `exit`, the idle loop, whose `sti; mwait; cli` and `wfi` come back masked) and
  `thread_start` (before its `irq::enable`). `Timer::stop` does not reach it. arm64's
  `interrupts_enabled` reads DAIF.I, bit 7, which is the right one.)

#### 7. kernel/src/mm/space.rs `install`, sys/sched/src/lib.rs `set_address_space`
- Verdict: findings
- Findings:
  - UNSOUND kernel/src/mm/space.rs:508 and sys/sched/src/lib.rs:1485-1491: the new `# Safety` of
    `set_address_space` states only the one-type rule. Its second rule is missing: the old space
    is returned and usually dropped at once, so no borrow lent by `with_address_space`, and no
    reference made from `address_space_at`, may be live across the call (`set_owner`'s contract
    says exactly this for the owner; `with_address_space` puts the duty on its own caller only).
    `install` is a safe function and `AddressSpace::with_current` is a safe function:
    `AddressSpace::with_current(|a| { drop(install(None)); a.anything() })` is safe code that
    uses a freed space. No caller does it today. Fix: add the rule to `set_address_space`, and
    make `install` `unsafe` with it (its callers in `proc`, `aio` and the tests each state that
    they are outside `with_current`), or have `install` refuse while a `with_current` borrow is
    out (a per-thread count in debug builds at least).
    - Resolution: fixed (the rule is in `set_address_space`'s contract, and `install` says why its callers keep it).

#### 8. drivers/block/nvme/src/lib.rs `give_up`, `attach`, `start`; fault.rs; kernel/src/devctl.rs test
- Verdict: findings
- Findings:
  - BUG drivers/block/nvme/src/lib.rs:1788: `lines.push(cx.irq(0)?);` is an exit after the
    controller is enabled that does not go through `failed`: a controller with no MSI-X whose
    INTx input cannot be had returns with `CC.EN` set, bus mastering on, and the admin rings and
    the identify page freed under it. It is the one exit left in `attach`. Fix:
    `cx.irq(0).map_err(|e| failed(&regs, e.into()))?`.
    - Resolution: fixed (that exit goes through `failed` too).
  - UNSOUND drivers/block/nvme/src/lib.rs:2045: `stop` (a detach, and what the bus calls when
    `start` fails: `binding.detach(StartFailed)` -> `stop` -> the instance dropped) writes
    `CC = 0` and returns: no wait for `CSTS.RDY` to clear and bus mastering left on, then the
    queues, PRP lists and identify page are freed. `give_up`'s own comment says why that is not
    enough ("a controller that reports a fatal status may never say it is no longer ready").
    `stop` should end the same way: wait for not-ready (bounded by `ready_timeout_ms`), then
    `self.pci.set_bus_master(false)`.
    - Resolution: fixed (`stop` ends with `give_up`: disabled, waited for, bus mastering off).
  - COMMENT drivers/block/nvme/src/lib.rs:1364: `give_up` clears `CC.EN` at once also when it is
    called because `CSTS.RDY` never came up; FreeBSD's `nvme_ctrlr_disable` waits for ready
    first in that case (the specification leaves an early clear undefined). Bus mastering off
    afterwards covers the memory either way; the comment cites `nvme_ctrlr_disable` as followed.
    - Resolution: comment corrected.
  - Checked: `failed` runs inside `map_err`/before `return`, so before the locals drop; every
    other `?` after the enable goes through it; `fail_next_attach` is consumed by the first
    attach that reaches the enable (any unit: fine for the test, which has one in flight); the
    test's asserts read what `give_up` read back from the hardware.

#### 9. drivers/gpu/arm/panthor/driver/src/{lib.rs,render.rs,work.rs}
- Verdict: sound
- Findings:
  - COMMENT drivers/gpu/arm/panthor/driver/src/lib.rs:194-196: doc comments run together again:
    `gone()` carries `ensure_booted`'s two lines ("Boots the firmware if it is not running yet
    ...") above its own, and `ensure_booted` has none.
    - Resolution: comment corrected.
  - Checked: lock order is core mutex -> window spin lock everywhere (the window lock is a leaf,
    held for one access, or three writes in `revoke`); the interrupt thread takes them one after
    the other, never nested the other way; the filter takes only the window lock, which masks
    interrupts, and reads 0 = stray after `revoke`, with every block masked in the same hold so
    the level line is down. A thread that was waiting for the core lock during `stop` runs
    `job_events` (returns: `fw` is `None`) or `mmu_events` (book-keeping only); its unmask after
    `revoke` is dropped by the window. Every card request takes `live()`; `ensure_booted` checks
    again under the lock; the worker is joined before `gone`; `fail_all` + `wake_all` after the
    lock is dropped leave no fence waiter (a retrying submit gets `ENODEV` from `live`).

#### 10. kernel/src/memdev.rs, arch/aarch64/src/cpu.rs `semihosting_exit` and `with_local`, arch/aarch64/src/fpu.rs `save`
- Verdict: findings (comment only)
- Findings:
  - COMMENT kernel/src/memdev.rs:132-142: "so no reference to it is made: the bytes are copied
    through the raw pointer" does not make the copy defined: a plain read that races with the
    page owner's write is a data race with or without a reference, and when the page holds `out`
    itself the foreign read is of memory `out: &mut [u8]` claims. The rest of this work uses
    volatile loads for memory others write (`FramePixels::get`, `frame_pointer_racy`); either do
    that here (a volatile byte or word loop) or say plainly that the race is accepted, as the
    old comment did.
    - Resolution: comment corrected.
  - Checked and sound: `semihosting_exit` (`inout("x0") => _`; `readonly` is right, the call
    writes no memory). `with_local`: `daifset #3` is I and F; the saved DAIF is read before the
    mask and written back whole, so D, A and a caller's already-masked I or F come back as they
    were; the closures are a few instructions and none re-enters; nothing relies on fast
    interrupt requests staying open inside them. `save`: Z at `area` + n x VL, P at
    `area + 32 x VL` + n x VL/8, the first-fault register in slot 16, read through `p0` after
    `p0` is stored in slot 0 and before it is loaded back from slot 0; `restore` mirrors it
    (slot 16 through `p0` first, then `p0`); the sizes match `area_size`.


BUG:
1. sys/sched/src/thread.rs:341 / lib.rs:984: `make_runnable`'s `drop(t)` can be the last reference in an interrupt handler; `Thread::drop` then spins in `OWNERS.synchronize` on its own CPU's section (very narrow window).
2. kernel/src/ptrace.rs:1469: `parked` yields only to equal-or-better threads; a stopped target that was preempted before it slept (one CPU, or all busy) gives a false `EBUSY` and missing core notes.
3. kernel/src/ptrace.rs:1512: `user_tls` reports that failure as base 0 with success.
4. kernel/src/panic.rs:132 / console.rs:946: a panic inside an NMI report keeps `NMI_REPORT` set, never forces the lock it may itself hold, and prints nothing.
5. drivers/block/nvme/src/lib.rs:1788: `cx.irq(0)?` leaves `attach` with the controller enabled and its DMA memory freed.

UNSOUND:
1. kernel/src/console.rs:972: the panic side still forces the console lock while a woken stopped CPU's NMI report holds it.
2. kernel/src/mm/space.rs:508 / sys/sched/src/lib.rs:1491: `install` is safe and `set_address_space`'s contract omits "no `with_current`/`address_space_at` borrow live".
3. drivers/block/nvme/src/lib.rs:2045: `stop` (detach, failed `start`) frees DMA memory after `CC = 0` with no wait for not-ready and bus mastering on.

Sound: items 3, 5, 6, 9 (4 of 10); item 10 has a comment finding only.

## The fourth review: the third pass's fixes and the new checks

A fourth review agent read the fixes for the third review's findings, and what the third pass
added (the count of user mappings per frame that test kernels keep, the policy rule for
`sched::Current`, `tests/user/sendrace.c`), on 2026-12-02: 4 BUG (two in the test-kernel check
as it first stood, two in the race test's handling of a party that dies), 3 UNSOUND, 14 COMMENT.

Read-only review of the working tree (`git diff d2842718`, committed or not). Nothing was built
or run. BUG = can go wrong with today's callers. UNSOUND = a safe interface or a SAFETY claim
that does not hold, with no caller found that trips it today (or only a diagnostic path).
COMMENT = text that is wrong, or a weakness that is not a defect of the kernel.

#### 1. sys/sched/src/thread.rs `OwnersSection`, `Thread::drop`; lock/mutex.rs `lock_slow`, `propagate`; lock/rw.rs `writer_running`
- Verdict: findings (the masking itself is sound; one hole left, in NMI context)
- Findings:
  - UNSOUND sys/sched/src/thread.rs:366 (with kernel/src/panic.rs:170): NMI context is still a
    hole. Masking interrupts does not keep an NMI out of a section, and the NMI report on CPU 0
    takes and drops `Arc<Thread>` clones (`ut.sched()` for every thread of every process). If
    the NMI landed inside an `OwnersSection` on CPU 0 and one of those clones is the last
    reference (the thread exited and was reaped while the report ran), `Thread::drop` spins in
    `OWNERS.synchronize` on its own CPU's slot for ever, inside the NMI. Operator-injected NMIs
    only, and the same report already takes `inner` (`t.report()`) and the process list's locks
    in NMI context, which can hang it sooner. Fix: the report must not hold thread references
    (read through the process's thread list without cloning, or skip the thread list when
    `OWNERS`' own slot is in a section), or say in the comment that NMI context is excluded.
    - Resolution: fixed (the NMI report leaks a thread reference it took when the NMI landed inside a look at a lock's owner, `sched::in_lock_owner_section`).
  - COMMENT sys/sched/src/lock/epoch.rs:86: `synchronize` still says "Thread context only (it
    sleeps)"; `Thread::drop` now calls it from any context with `hal::spin_hint`, and its own
    comment says so. One of the two is wrong.
    - Resolution: comment corrected.
  - COMMENT sys/sched/src/thread.rs:365-369: the comment speaks only of the spin. A `Thread`
    dropped in a handler also drops its fields there: the FPU area (heap free) and, for a user
    thread that left by `thread_exit` (which never calls `install(None)`), its `space`
    reference. That is no worse than `load_space`'s `drop(loaded)` inside a switch, and exit
    and exec empty a shared space first (`old.clear(s)`), but it is what "any context" now
    covers and it is not said. The lock list should also name the run queue's lock:
    `propagate` takes it inside the section (`set_priority_locked`), so a last reference must
    not go with a run-queue lock held either (none does today).
    - Resolution: comment corrected.
  - Checked and sound: `enter` masks first, then enters (the inner `irq::disable`/`restore` of
    `Epoch::enter` leaves the mask); `drop` ends the section first, then restores: the other
    order would reopen the window. The `PreemptGuard` inside the section drops with interrupts
    masked; no preemption can be owed then (nothing in the three sections sets the owed flag,
    and no interrupt arrives). `lock_slow` and `writer_running` are two loads. `propagate` has
    one caller, `block`, which already ran it with interrupts masked and the waiter spin lock
    held, so nothing in it is newly masked: its thread locks and run-queue lock are spin locks,
    `kick` is `wake_idle` or one IPI sent without waiting for an answer (xAPIC waits only for
    its own send-pending bit). No `Arc<Thread>` is dropped inside any section. No holder of a
    thread's `inner` or of a run-queue lock drops a `Thread`: `make_runnable`'s early return
    drops `inner` before `t` (declaration order), its normal path drops `inner` explicitly
    first; `set_priority_locked` moves the reference it takes off the queue back on; the
    wait queue's wakes pop under the queue lock and call `make_runnable` after it; `reap` drops
    with no lock. No cycle found through a handler that synchronizes while holding a driver or
    wait-queue lock: a section waits only for `inner` and run-queue locks, whose holders take
    nothing else.

#### 2. sys/sched/src/thread.rs `while_asleep` (accepts `Runnable` with `on_cpu` false)
- Verdict: sound
- Findings: none. The switch (sys/sched/src/lib.rs:1305-1319) does, for the incoming thread:
  wait for `on_cpu` clear, `on_cpu.store(true)`, then at once `next.inner.lock()` (state,
  `pct`, `cpu`, `since`), and only after that block: the outgoing thread's `fpu::switch_out`
  and thread pointers, `hal::switch`, and on the incoming side `finish_switch` -> `load_space`
  (reads `tls`) and `fpu::switch_in` (reads the area). Nothing of `next` is read between the
  store and the lock. So if `while_asleep` holds `inner` and read `on_cpu` false, a CPU that
  then claims the thread stops at `inner.lock()` until the closure is done; if the store came
  first, `while_asleep` returns `None`. A thread requeued by its own CPU is `Runnable` with
  `on_cpu` true until `finish_switch` clears it, which is after its registers and thread
  pointers were saved (`None` until then). The same-thread case (`pick_next` returns the
  current thread) keeps `on_cpu` true throughout (`None`). `steal` and `tick` use `try_lock`
  on `inner` and skip the thread. The new doc comment is accurate.

#### 3. kernel/src/ptrace.rs `parked`, `user_tls`, `with_frame`
- Verdict: sound (comment findings)
- Findings:
  - COMMENT kernel/src/ptrace.rs:1454, 1458, 1466-1469, 1490, 1494, 1930-1931, 1939: `parked`'s
    doc and six SAFETY comments still say the thread "is asleep" or "is held asleep"; the
    condition is now "off every CPU, asleep or queued". The argument they make (not loaded or
    saved while `inner` is held) holds for both.
    - Resolution: comment corrected.
  - COMMENT kernel/src/ptrace.rs:1515-1519: with `Runnable` accepted, a failure of `parked` does
    mean the thread ran on a CPU through all 100,000 tries, so "let go or killed" is right for
    a stopped thread; the function still answers a success with base 0 in that case and when
    `sched()` is `None` (`PT_GETFSBASE` returns 0 with no error). Acceptable as said; it is a
    choice, not an invariant.
    - Resolution: left as it reads: a choice, as the finding says.
  - Checked: `with_frame` copies out, runs the closure on the copy, writes the whole frame
    back. Every caller is a request on a stopped thread or the caller itself (`read_regs`:
    ptrace.rs:910, 1579; the dump's threads are parked), so a read-only request's write-back
    meets no writer; the one way a stopped thread runs under a request (SIGKILL) ends in exit
    and never returns through the frame. For the caller's own frame the sequence is
    single-threaded. A closure that fails half way (`set_regs` returning `EINVAL`) has its
    partial changes written back, as the in-place version had.

#### 4. kernel/src/panic.rs `NMI_REPORT` cleared in `panic` and `fatal_trap`; kernel/src/console.rs `print_panic`
- Verdict: findings (the fix for the silent panic is right; review 3's UNSOUND is documented, not fixed)
- Findings:
  - UNSOUND kernel/src/console.rs:974: unchanged in substance. The SAFETY comment now lists the
    case as "not covered" instead of removing it: a stopped CPU (`on_call_ipi` ->
    `halt_forever`, interrupts masked) is woken by an NMI, `panic::nmi` runs its report, takes
    `CONSOLE` properly by `try_lock`, and the panicking CPU's next `out!` finds it held and
    forces: two CPUs write `Sinks` through `&mut` at once. Needs an NMI injected during a
    panic's printing. A two-line fix exists: `panic::nmi` returns at once when
    `smp::stopping()` and this CPU is not the one that panicked (a stopped CPU has nothing to
    report that the panic does not), or `print_panic` waits (bounded) while any other CPU's
    `NMI_REPORT` is set before it forces.
    - Resolution: fixed (an NMI on a CPU that did not panic prints nothing once a panic has begun; what is left is a report already being printed when the panic begins, which the wait for the other CPUs covers as it covers any CPU that does not stop).
  - Checked and sound: a panic or fatal trap inside an NMI's report clears this CPU's flag
    first, so its `out!` lines take `stopping() && !in_nmi_report()`, `try_lock` fails if this
    CPU holds the lock, and it forces: it prints. The CPU never returns to the report, so the
    flag is not needed again; `PRINTING` stays set and later NMIs on other CPUs spin, as good
    as stopped. Nested branch (`PANICKING` already set): one line, forced, then halt, which is
    the "second CPU that panics" case the comment names. Faults inside the backtrace walk go
    through fault probes, not `fatal_trap`, so the flag is not cleared under a live report.
    `Relaxed` on a per-CPU flag written only by its CPU is enough.

#### 5. drivers/block/nvme/src/lib.rs `give_up`, `attach`, `stop`; fault.rs; kernel/src/devctl.rs test
- Verdict: sound (comment findings)
- Findings:
  - COMMENT drivers/block/nvme/src/lib.rs:1676, 1682, 1685, 1693: the exits before the enable
    leave bus mastering on (attach turned it on at 1666) and, for the first three, the
    controller as firmware left it (possibly enabled, with firmware's queue addresses, memory
    that is free RAM after `ExitBootServices`). An idle controller does no DMA, so this is
    hardening only: `child.set_bus_master(false)` on those returns, or turn it on after the
    reset at 1693.
    - Resolution: fixed (those exits turn bus mastering off too).
  - COMMENT drivers/block/nvme/src/fault.rs:49-62: `give_up` now runs at every `stop` and records
    there too, so `gave_up()`'s doc ("as the last failed attach left them") is no longer what
    it holds; the test is safe only because `fail_next_attach` zeroes it after the detach.
    - Resolution: comment corrected.
  - COMMENT kernel/src/devctl.rs:510-513: the driver has no way to refuse a detach (no quiesce),
    so "nvme0 is in use and does not detach" can come only from the bus, and the test detaches
    nvme0 whatever is open or mounted on it. Confirm no ktest that runs earlier leaves a file
    system on `nda0` mounted (later cases look `nda0` and `nvme0` up by name again, which is
    fine). Both skips ("no nvme0", "in use") pass silently.
    - Resolution: noted; the skip stays for a driver that learns to refuse.
  - Checked: every exit of `attach` after `CC.EN` goes through `failed` (the ready wait, the
    injected fault, the identify page, identify, `cx.irq(0)`, each queue's rings, queue
    creation, the PRP lists, the admin PRP list); `failed` runs before the locals drop. Attach
    turns bus mastering on itself (1666), so a reattach after `stop` works. `stop`: watchdog
    joined, CAM and nodes and disks gone, in-flight waited for, the shutdown notification and
    its wait while the controller is still enabled and mastering, then `give_up` (mask,
    `CC = 0`, wait at most 1 s, bus mastering off), then what is left ended with `Gone`.
    Nothing after `give_up` needs the controller or bus mastering: the completions are from
    memory, MSI-X release and handler removal are configuration writes, a handler that still
    runs reads registers (memory decoding stays on) and rings that live until the instance
    drops. A user reset still in flight holds its own `Arc<Controller>` and can only re-enable
    a controller that cannot master. The test cannot pass vacuously on the injected exit:
    `GAVE_UP` is zeroed after the detach's `stop`, and only the failed attach's `give_up` sets
    it before the asserts; if the fault is not consumed there, the `expect` or the last
    `assert_eq!(.., Attached)` fails the run, so a passing run leaves the fault disarmed and
    nvme0 attached.

#### 6. sys/sched/src/lib.rs `set_address_space` contract; kernel/src/mm/space.rs `install`
- Verdict: findings
- Findings:
  - UNSOUND kernel/src/mm/space.rs:508-513: `install` is still a safe function whose `unsafe`
    block is justified by a claim about all of its callers, and `AddressSpace::with_current`
    is safe: `AddressSpace::with_current(|a| { drop(install(None)); a.size(s) })` is still safe
    code that uses a freed space. The contract text added to `set_address_space` is right; the
    obligation was not passed up. Fix as review 3 said: make `install` `unsafe` with the rule
    (seven call sites), or count `with_current` borrows per thread in debug builds and assert
    zero in `install`.
    - Resolution: fixed (`install` is an `unsafe fn` with the rule as its contract; each of its nine calls says why it holds).
  - COMMENT kernel/src/mm/space.rs:510-512: the list of callers is incomplete. Callers found:
    kernel/src/proc.rs:2077 (exec), 3165 (a new thread's start), kernel/src/aio.rs:516, 577,
    871, 942 (the workers), and, not named, kernel/src/proc.rs:2545 (`Process::exit`) and
    kernel/src/tests.rs:5656, 5660 (`enter`/`leave`). None is inside a `with_current` closure
    today (the 9 `AddressSpace::with_current` closures are `map_object`, the fault handler,
    and the `mmap`/`mprotect`/`mlock` helpers; none reaches exec, exit or a worker's loop), so
    the claim is true once the list is completed.
    - Resolution: fixed with the one above.

#### 7. kernel/src/mm/mod.rs `mod freed`; marks in mod.rs and dma.rs; checks in space.rs; started from tests.rs
- Verdict: findings (the marking is sound; the check in `AddressSpace::drop` is not)
- Findings:
  - BUG kernel/src/mm/space.rs:1706-1721 (with 733-738, 748-764): false panic. `revoke_all`
    walks `live_spaces()`, which is `Weak::upgrade`: a space whose last reference has gone
    (its `Drop` running, or about to) is skipped, and the page daemon then frees the victims
    although the dying space's leaves still name them. That is harmless (no CPU has the space
    loaded, as `Drop`'s own comment says), but the new walk in `Drop` reads those leaves and
    `check_mapped` panics on a frame freed between the count reaching zero and the walk
    reaching the leaf. The ordinary exit takes this path: `Process::exit` drops the space
    without `clear` when it holds the only reference (kernel/src/proc.rs:2553-2557), so every
    leaf is still there. A process exiting while the page daemon evicts its pages (any test
    under memory pressure) can hit it; the window is the length of the walk, which grows with
    the process. Fix: drop the check from `Drop` (leaves of a space nothing can load are not
    mappings), or in test kernels call `clear` (which runs under the map lock, where the
    daemon's revocation is serialized with it) before the last reference goes.
    - Resolution: fixed (in test kernels an ending address space counts its entries out and leaves the registry, and the page daemon waits for one that is ending before it frees).
  - BUG kernel/src/mm/space.rs:1710-1715: the same block collects every leaf address in a `Vec`
    inside `Drop`: 8 bytes a mapped page, one contiguous heap block (2 MiB for a process with
    1 GiB resident), allocated while a process exits, which is when memory is short. An
    allocation failure there is a panic of the test kernel. `for_each_leaf` also walks the
    kernel's half of an x86_64 root (entries 256 to 511 are the kernel's shared tables) on
    every exit, unlocked, and throws those leaves away by `va < USER_END`: wasted time on every
    exit in a test kernel, and reads of tables other CPUs are writing. If the check stays,
    walk `[0, USER_END)` only and check in the callback (`clear` over the range does both
    with no allocation).
    - Resolution: fixed (the entries are counted out by `PageTable::clear` over the user half, with no allocation).
  - COMMENT kernel/src/mm/mod.rs:387-393: one legitimate case of a user table mapping a frame
    that is free: `/dev/mem`'s `mmap` (kernel/src/memdev.rs:224) maps physical pages the
    mapper does not own. A test that maps managed RAM through it and unmaps after the owner
    freed the page would panic. None found today (firmware tables and low memory are not
    managed frames); say so in the module comment.
    - Resolution: fixed (only pages that objects free are checked; the comment says why).
  - Checked and sound: `start` stores `LEN` before `WORDS` (both `Release`) and `word` loads
    `WORDS` first, so a non-null pointer always comes with its length; called once; the slice
    is leaked. Order of marks against the allocator: `free_pages` marks before the frame goes
    back, the allocating side marks after it has the frame, so for one frame a free's mark
    always precedes the next allocation's clear; between the two the frame is not yet
    anyone's to map. No path hands out a frame without clearing its mark: `alloc_locked` and
    the magazine are reached only through `alloc_pages_unmarked` (one caller,
    `alloc_pages_for`); `alloc_single_pages_block` and the DMA allocator mark; those are all
    the users of `PHYS` (mod.rs and dma.rs only). Page-table frames come from `alloc_pages`.
    Boot allocations and `low_pages` are never freed through `free_pages`, so never marked.
    Frames that are not RAM (device memory, the framebuffer) are past the bitmap or never
    marked. User tables hold 4 KiB leaves only (`clear` and `each_leaf` act at level 1), so
    there is no superpage case in `clear`; the walk in `Drop` masks the offset. `unmap_locked`
    clears the tables before `map.remove` frees the pages, under the map lock that
    `each_mapping` takes, so the three `clear` checks do not race the daemon. The DMA free
    path marks through `free_pages`.

#### 8. xtask/src/policy.rs `current_violations`
- Verdict: sound for the tree as it is (no line outside `sys/sched` and `xtask` matches either test); comment findings
- Findings:
  - COMMENT xtask/src/policy.rs:78: the `"ManuallyDrop"` keeper never matches its natural form:
    the text before `sched::current()` in `ManuallyDrop::new(sched::current())` ends with
    `ManuallyDrop::new(`, not with `ManuallyDrop`. Use `"ManuallyDrop::new("`.
    - Resolution: fixed.
  - COMMENT xtask/src/policy.rs:69-73: the doc claims more than the rule does. `use
    sched::{Current, ..}` names the type without the text `sched::Current`; `Current` is
    `Copy`, so `let c = sched::current(); v.push(c);` (the rule's own first test allows the
    `let`) keeps one with no flagged line; `Some(..)`, `vec![..]`, `.insert(`, `.push_back(`,
    and a call that rustfmt breaks over two lines are not seen. It is a lint for the direct
    forms; say that.
    - Resolution: comment corrected.
  - COMMENT xtask/src/policy.rs:95-99: misfires to expect later: `v.push(sched::current().tid())`
    and `Box::new(sched::current().name())` keep a value read from the thread, not the handle,
    and are flagged; a `//` inside a string literal earlier on the line hides the rest of it.
    - Resolution: fixed (only the handle itself, `sched::current()` followed by the closing parenthesis, is flagged).

#### 9. tests/user/sendrace.c
- Verdict: findings
- Findings:
  - BUG tests/user/sendrace.c:138-145: the four parties that are not the receiver keep `sv[1]`
    open (each child closes only `sv[0]`). If the receiver dies or leaves its loop early (a
    failed `read`, a signal: the outcomes the test is there to catch), the socket still has
    readers that never read, the parent's `sendfile` blocks for ever once the buffer is full,
    and the failure is a hang until the harness's timeout instead of a report. Fix: the
    children other than the receiver `close(sv[1])`.
    - Resolution: fixed (each party keeps only its own end).
  - BUG tests/user/sendrace.c:139, 85, 47-63, 91, 103: children that outlive the test. A `fork`
    that fails for the second or a later child returns without `done = 1`; the parent killed
    by the harness's timeout, or leaving through `bus` (`_exit(9)`), never sets it either.
    `writer`, `storer`, `cutter` and `toucher` then spin on `!done` for the rest of the run,
    on four CPUs' worth of time and with both files held. Fix: set `done` on every exit of
    the parent, and have the children leave when `getppid()` changes (or `alarm`).
    - Resolution: fixed (an alarm in each party; `done` is set on every failing exit of the parent).
  - COMMENT tests/user/sendrace.c:87-113: the second file's truncation is raced with `pwrite`,
    `pread` and mapped touches only; no `sendfile` reads it. A lent page that truncation frees
    is the case docs/HARDENING.md's row is about, and it is not exercised. Its contents and
    the results of `toucher`'s `pwrite`/`pread` are never looked at, and no party counts its
    iterations, so a run in which the racers barely ran passes the same.
    - Resolution: fixed (the sender also sends the file that is being cut, to a second socket).
  - COMMENT tests/user/sendrace.c:84: `in_touch` is read in a signal handler: make it
    `volatile sig_atomic_t`. As written it works (the store precedes the `sigsetjmp` call),
    and the handler and the flag are per process after `fork`, which is right: only `toucher`
    sets it, any other party's SIGBUS or SIGSEGV is `_exit(9)` and counted by `waitpid`.
    - Resolution: fixed.
  - COMMENT: nothing under `xtask/` or `kernel/` names `sendrace`; it is built with the other
    `tests/user` programs but only docs/HARDENING.md refers to it. Confirm a case runs it.
  - Checked: the receiver's offset arithmetic is right (the stream is whole passes over the
    file in order, and `n` is what `sendfile` queued); the counters and `done` are in the
    shared anonymous mapping, so the children's `bad++` reach the parent; `sent == got ==
    ROUNDS * SIZE` cannot hold vacuously; `sendfile` cannot return 0 bytes with success (the
    first file is never cut); nothing is buffered in stdio before the forks.


BUG:
1. kernel/src/mm/space.rs:1706-1721: the test-kernel check in `AddressSpace::drop` panics falsely when the page daemon (which skips a dying space: `live_spaces` is `Weak::upgrade`) frees a page the dying space's leaves still name; the ordinary exit drops the space with every leaf in place.
2. kernel/src/mm/space.rs:1710-1715: that check allocates a `Vec` of every leaf inside `Drop` (a large block at exit, under memory pressure: allocation failure is a panic) and walks the kernel half of an x86_64 root unlocked on every exit.
3. tests/user/sendrace.c:138-145: the non-receiver children keep `sv[1]`, so a receiver that dies turns the failure into a parent blocked in `sendfile` for ever.
4. tests/user/sendrace.c:139, 85: a failed `fork`, a killed parent, or the parent's `_exit(9)` leaves four children spinning on `!done` for the rest of the run.

UNSOUND:
1. sys/sched/src/thread.rs:366 / kernel/src/panic.rs:170: an NMI inside an `OwnersSection` on CPU 0 whose report drops the last `Arc<Thread>` spins in `OWNERS.synchronize` for ever (NMI context is not covered by the masking).
2. kernel/src/console.rs:974: the panic side still forces the console lock while a woken stopped CPU's NMI report holds it; the comment now admits it instead of closing it.
3. kernel/src/mm/space.rs:508: `install` is still safe; its SAFETY comment rests on a list of callers that nothing enforces (and that omits `Process::exit` and the tests).

Sound: items 2, 3, 5, 8 (4 of 9; 3, 5 and 8 with comment findings only).

## The fifth review: what the fourth review's fixes changed

A fifth review agent read only what was written after the fourth review (the count of user
mappings as it now stands, the wait for an ending address space, `install` as an `unsafe fn`
and its nine calls, the NMI report's changes, `nvme`'s exits before the enable, the race
test), on 2026-12-02: 1 BUG and 2 UNSOUND in the test-kernel check, 2 UNSOUND in the NMI
report, 8 COMMENT. Its fixes are a few lines each, are tested, and were read by the lead
alone: the reviews end here, at fixes of that size.

Read-only review of the working tree (`git diff 9b8e6f4f`). Nothing was built or run. BUG = can
go wrong with today's callers. UNSOUND = a claim or a check that does not hold, with no caller
found that trips it today (or only under conditions named). COMMENT = wrong text, or a weakness
that is not a defect of the kernel.

#### 1. kernel/src/mm/mod.rs `mod mapped`; kernel/src/mm/space.rs `set_leaf`, the `clear` callbacks, `Drop`; `KernelPages::free`
- Verdict: findings (the counting is complete; the check can fire falsely for a space that is ending)
- Findings:
  - BUG kernel/src/mm/space.rs:742 (with 762): `with_map` still prunes dead `Weak`s when the
    list is 64, 128, ... long. In a test kernel the only dead entries are spaces between their
    last reference and the end of their drop, which is exactly what `wait_for_ending` looks
    for. Path: 64 or more spaces registered (zombies and CPUs' loaded spaces count); space D's
    last reference goes on CPU 1 (not yet at `table.clear`, 1728); a fork or exec on CPU 2
    prunes D's entry; the page daemon's `revoke_all` skipped D (no upgrade),
    `wait_for_ending` sees nothing, `Evicted::free` -> `mapped::freeing` panics "freed while
    N user page-table entries map it" on correct code. Narrow (needs the daemon evicting a
    page D maps at that moment). Fix: no prune under `ktest` (the drop deregisters there).
    - Resolution: fixed (test kernels do not prune the list; each ending space leaves it itself).
  - UNSOUND kernel/src/mm/space.rs:1328 (with sys/vm/src/object.rs:2143, sys/vm/src/map.rs:880):
    the same hole outside the page daemon. `Outcome::Shared` calls `revoke_all` with no
    `wait_for_ending`; the older page stays in the object below, and the next `collapse` of
    the shared shadow (any later fault of the writer at an index the shadow lacks: `lookup`
    folds with `fold` true whatever the shadow's mappers; or its next fork) frees that page
    because the shadow now holds the index. A space that shares the shadow and is ending
    (skipped by `revoke_all`, entries still in its map, tables not yet cleared) still counts
    the page: false panic. Needs `minherit(INHERIT_SHARE)`, a fork, a copy-on-write fault and
    an exit racing; no test in the tree uses `minherit`, so not hit today. Fix:
    `wait_for_ending` after that `revoke_all` too (no map lock is held there).
    - Resolution: fixed (the wait is at the end of `revoke_all` itself, for every caller).
  - COMMENT kernel/src/mm/mod.rs:394-418: the table is dense up to the top of RAM (4 bytes a
    frame), built by a mapped iterator. Fine for QEMU's layouts; RAM that starts high (the
    Orange Pi's at 0x80_0000_0000) would ask the heap for over 2 GiB in one piece if a test
    kernel ever ran there. `start` twice would also swap in a second table; it has one caller.
    - Resolution: noted: 4 bytes a frame up to the top of RAM, in test kernels only.
  - Checked and sound: `counts::of`: the length is stored (Release) before the pointer and
    read after a non-null pointer (Acquire), the slice is leaked, `i < LEN`; the reference is
    to an atomic. Every write or removal of a user leaf is counted: `PageTable::set` is
    called only in `set_leaf` (space.rs:96; the five former `tables.set` sites all go through
    it), `clear` only at 790, 1200, 1242 and in `Drop`, each with the callback; `protect`
    (1249, 1279: mprotect, fork) and `age` (829) rewrite attributes and keep the address
    (lib/cpu/pt/src/lib.rs `protect`, `age`); `map`/`unmap` are used only on the kernel's
    tables (mm/mod.rs); `free_tables` only in `Drop`, after the counted `clear`; fork gives
    the child empty tables; exec and exit go through `unmap_locked` (clear, then
    `map.remove`, so `Entry::release` -> `free_range` comes after the count is taken off).
    `set_leaf` counts nothing when `set` fails (it fails before the slot is written) and
    takes the replaced entry off first. Nothing is mapped before `start`: the test runner is
    the first thing after `net::init` in a test kernel and no user space exists before it;
    the warm-reset first boot returns before `start` and makes none. `Drop`'s `clear` over
    `[0, USER_END)`: user root entries only on both architectures (x86's copied kernel half
    is above), 4 KiB leaves only (the tables are made with `Size4K` and written by `set`),
    and `each_leaf`/`walk` skip absent entries at every level, so it costs what
    `free_tables` costs. A fault holds the map's lock from `resolve` to `set_leaf`, and
    every free of a mapped object's page is behind that lock (`unmap_locked`), behind
    `revoke_all` under it (page daemon), or behind "no map entry reaches the object"
    (`truncate`/`deallocate`: reference count 1; `drop_clean_in`: `is_mapped`; `Object::drop`
    and `collapse` of a privately held chain: the entries' maps drop after their spaces'
    tables were cleared). Swap-out marks the page `paging` in `pick_anon`, before
    `revoke_all`, so no fault maps it again before `swap_out_done`. Frames above the table
    and device frames are skipped on both sides alike.

#### 2. kernel/src/mm/space.rs `wait_for_ending`, the deregistration in `Drop`; kernel/src/mm/pageout.rs
- Verdict: findings
- Findings:
  - UNSOUND kernel/src/mm/space.rs:762-766: the wait is `yield_now` at the daemon's `KERNEL`
    priority, and `yield_now` gives the CPU only to an equal or better thread
    (sys/sched/src/lib.rs:1115). A thread of lower priority that was preempted inside
    `AddressSpace::drop` (exec's drop of the old space, an asynchronous I/O worker's, a
    test's `leave`; the walk of a large space's tables is long enough) and sits on the
    daemon's CPU's queue does not run there again; it is rescued only when another CPU goes
    idle and steals it (`steal` runs only on an empty queue and never takes a bound thread).
    With one CPU online, a thread bound to that CPU, or no CPU going idle, the daemon spins
    for ever. Today's runs are `-smp 4` and CPUs idle under memory pressure, so not seen;
    the daemon has a `Sleepable` at both call sites: sleep a tick between looks.
    - Resolution: fixed (the wait sleeps a millisecond between looks).
  - Checked and sound: no dead `Weak` stays for ever: every space is made by `with_map`,
    which registers it right after `Arc::new` with nothing fallible between; no
    `Arc::try_unwrap`/`into_inner` of a space exists, so `Drop::drop` runs in place and
    `self` is the address `Weak::as_ptr` gives (also through `Arc<dyn sched::AddressSpace>`);
    the entry stays, dead, from the count reaching zero to the `retain` at 1744, which covers
    the window before `Drop::drop` starts. The drop takes only spin and preempt locks
    (`Frames`, `ASIDS`, `SHM`, `SPACES`) and allocates nothing, so it never waits on the
    daemon. A last reference dropped by the daemon itself (`live_spaces`' upgrades, at the
    end of each turn of `revoke_all`/`age_all`) drops synchronously before the wait. The
    `Weak` dropped under `SPACES` in `Drop` frees nothing (the `Arc`'s own weak count is
    still held). The `while` condition's guard is released before the yield. A drop inside
    a switch (`load_space`) has interrupts masked and holds no scheduler lock.

#### 3. kernel/src/mm/space.rs `install` (`unsafe fn`) and its nine calls
- Verdict: sound
- Findings:
  - COMMENT kernel/src/tests.rs:5655-5664: `enter` and `leave` are safe functions around the
    unsafe call, justified by what their 22 callers do: the obligation is hidden again one
    level up (test module only; no caller is inside `with_current`).
    - Resolution: noted: the tests' own helpers, called from their top level.
  - Checked: `AddressSpace::with_current` has eight callers (space.rs:1797 the page fault,
    pciio.rs:271, syscall/mem.rs:218, 323, 330, 385, 407, 429); none of the closures reaches
    exec, process exit, a thread's start, the asynchronous I/O workers' loops or the tests'
    `enter`/`leave` (a fault that fails returns its error and the signal is taken at the
    return to user mode; map operations sleep but return). aio.rs:517, 874 are the two
    workers' loops, 579 and 946 are `run` and `socket_job`, called only from those loops;
    proc.rs:2079 (exec, new space by `Arc`, old one held in `old`), 2550 (exit), 3171 (first
    statement of a new thread). No use of `sched::with_address_space` or `address_space_at`
    outside `with_current`. Each comment is true.

#### 4. kernel/src/panic.rs `PANIC_CPU`, the early return in `nmi`, `forget` under `in_lock_owner_section`; sys/sched/src/lib.rs, lock/epoch.rs
- Verdict: findings (review 4's two holes are narrowed, not closed)
- Findings:
  - UNSOUND sys/sched/src/lock/epoch.rs:88-94 (with 156-159, kernel/src/panic.rs:198): the
    test reads `depth`, but `synchronize` waits on `observed`. `EpochGuard::drop` lowers the
    depth first and clears `observed` after; an NMI between the two finds depth 0, so
    `entered_here` says false, the report drops `t`, and if that is the last reference
    `Thread::drop` spins in the NMI on this CPU's own stale `observed` for ever. Two
    instructions wide, operator NMI on CPU 0 only. Fix: `depth != 0 || observed != 0` (the
    entry side, depth raised before `observed` is published, is covered by the depth).
    - Resolution: fixed (`entered_here` also takes an epoch still published).
  - UNSOUND kernel/src/panic.rs:176 (`crate::proc::all()`): only `t` is guarded. The report's
    own process references are dropped at the end of each turn; one that is the last (the
    process was reaped during the report) drops the process and whatever thread references
    it still owns, in the NMI, section or not. Same class as review 4's finding, narrower.
    - Resolution: fixed (the processes' references are leaked under the same condition).
  - COMMENT kernel/src/panic.rs:15, 42-44, 90-92: two CPUs that panic at once both store
    `PANIC_CPU`; the later store wins, the earlier `swap` wins. If they differ, the CPU that
    goes on printing is not `PANIC_CPU`, and the one that halted is: an NMI then reports
    from the halted CPU through the lock the other forces (the case the return was written
    for), and the doc ("either then says so and halts") is not what happens: one halts, one
    goes on. `compare_exchange(u32::MAX, me)` decides both with one store.
    - Resolution: fixed (compare and exchange).
  - COMMENT kernel/src/panic.rs:133-137: a CPU that did not stop (spinning with interrupts
    masked, "N of M other CPUs did not stop") is the one whose NMI report would say where it
    spins; the harness's NMI to every vCPU of a hung guest (xtask/src/qemu.rs:501) now gets
    nothing from it once any CPU has panicked.
    - Resolution: left: a CPU that did not stop for the panic is named by the panic's own report (`report_stop`); its NMI report is given up for the console lock's rule.
  - COMMENT kernel/src/panic.rs:198-200: inside a section every thread of every process gets
    a leaked reference, not only one that was the last: none of them is ever freed (stack,
    FPU area, and the address space a thread that left by `thread_exit` still holds).
    Acceptable for an operator's NMI; say so.
    - Resolution: left: the leak is of references, once, in a report an operator asked for on a system that is being diagnosed.
  - Checked and sound: the kernel tests' counting is before the new return and unchanged
    (`EXPECTED_NMIS` first). Stopping the other CPUs is the call IPI (`intc::send_call`,
    `on_call_ipi`), not an NMI; no watchdog in the kernel sends an NMI (`send_nmi` has only
    the test as caller) and `nmi` never panics itself, so nothing that must report is
    silenced. `PANIC_CPU` is stored before `PANICKING` is set, so a CPU that sees the flag
    sees a CPU number. `entered_here` reads this CPU's slot of `OWNERS`, the same index
    `enter` writes. `preempt_disable` in an NMI: the exit can find depth 0 with a preemption
    owed only if the NMI landed inside another exit; `owed_preempt` then clears the flag and
    does not switch (interrupts were masked), and `need_resched` stays set for the next
    interrupt: a late preemption, and the report's locks did the same before this change.

#### 5. drivers/block/nvme/src/lib.rs `refuse`, `inspect_err`
- Verdict: sound (one comment)
- Findings:
  - COMMENT drivers/block/nvme/src/lib.rs:1702, 1703, 1711: three exits before the enable
    still leave bus mastering on (`dma_tag` twice, the admin `Rings::new`). The controller
    was reset and confirmed not ready by then, so it masters nothing; for the stated aim add
    the same `inspect_err`, or build `failed` before the reset.
    - Resolution: fixed.
  - Checked: `refuse` and the `inspect_err` closure borrow `child` (an `Arc<PciChild>`)
    shared, as `failed` does later; `regs.stride` is a different local; `set_bus_master`
    takes `&self`. A later attach turns bus mastering on itself (1666) before anything
    needs it, and memory decoding is left on, which the read-all-ones case does not mind.

#### 6. tests/user/sendrace.c
- Verdict: sound (comment findings)
- Findings:
  - COMMENT tests/user/sendrace.c:184, 196: the new part can pass vacuously. The result of
    `sendfile` on the file being cut is thrown away and `cut_sent` is only printed: a
    kernel that fails every such call (or always sends nothing) prints "0 of the file being
    cut" and passes. Fail when `cut_sent == 0` (24 tries of 256 KiB against a file that is
    empty only between two `ftruncate` calls cannot all come to nothing), and on an error
    other than `EPIPE`/`EINTR`/`EAGAIN`.
    - Resolution: fixed (an error is counted, and nothing sent of that file fails the test).
  - COMMENT tests/user/sendrace.c:182: the cut file is sent once per round when `sendfile`
    sends all it is asked (the offset is a multiple of 256 KiB only at 2 MiB then): 24 sends
    in the whole run against a cutter that sleeps 500 us a turn. Thin for a race test.
    - Resolution: left: 24 sends against some 4,000 cuts.
  - Checked: no hang found. Every child closes both sending ends and the receiving end that
    is not its own, the parent closes both receiving ends, `SIGPIPE` is ignored: a dead
    receiver or drain is `EPIPE` (the main loop fails with `done` set; the second is
    ignored), and the readers see end of file when the parent closes or dies. The four
    loopers leave on `done`, which every exit of the parent after the forks sets. Children
    carry `alarm(600)`, so `waitpid` is bounded; a child killed by it is counted wrong. The
    main part is not vacuous: `sent == got == ROUNDS * SIZE`, every byte checked against the
    stream offset, the file checked after. `in_touch` is `volatile sig_atomic_t` and the
    jump restores the mask.

## The sixth review: pages by address, `sendfile`'s copy, and the test of `panthor`'s detach

After the fifth review two interfaces were still unsound by the rules for references, and
`panthor`'s fix for a detach under an open file had no test. The lead changed all three on
2026-12-03 (`vm::object::PageBytes` in place of `&mut [u8]` in `PageOps::access`,
`Object::access`, `vfs::Uio` and the buffer objects' `with_page`; `sendfile` sending a copy;
`panthor_detaches_under_an_open_file` on a test bus), and a sixth review agent, which had
written none of it, read the working tree (`git diff 25c67a58`). Nothing was built or run by
it.

Its verdict on the aim: no place is left that forms `&[u8]`, `&mut [u8]` or `&T` over page
memory that a user mapping, a `write` on another CPU, or truncation can change. The three
there were (the slice in `KernelPages::access`, the one handed to `Pager::write_back`, and
`sendfile`'s `PageRun::contiguous`) are gone, and the copies go by address. Its list of every
other slice over memory that programs can map (the fresh page in `alloc_filled`, the shared
page before any mapping, `devstat`'s atomics, the early framebuffer, the mbuf's `FilePage`,
the pagers' buffers, the buffer cache) classes each as exclusive where the slice is made.

- BUG sys/vm/src/object.rs `Object::write_run`: the fallback for no memory (one page at a
  time) had come to allocate, for the copy it gives the pager, and `Vec::reserve` aborts where
  it cannot: a `sync` under memory pressure would panic instead of writing the page.
  - Resolution: fixed. One page is kept back (`SparePage`, as FreeBSD keeps buffers for its
    pageout); with no memory the run goes through it a page at a time, after whoever has it
    (the seventh review's finding: at first a second writer got an error instead). `PageBytes::append_to` no longer
    allocates (its caller reserves), and the two page-to-page copies after a lost race go
    through a 256-byte buffer, one `access` at a time (`copy_page`).
- BUG drivers/gpu/firmware/gop-kms/src/lib.rs `GemPixels::chunk`: a 4,096-byte array on a
  16 KiB kernel stack, filled with a whole page for every piece of every line copied.
  - Resolution: fixed. `Pixels::chunk` is told how many bytes are wanted and copies only
    those, 512 at a time.
- UNSOUND kernel/src/syscall/sendfile.rs: the copy of the page was a whole page whatever was
  sent, and its allocation could not fail (a panic where the code around it gives `ENOBUFS`).
  - Resolution: fixed. Only the bytes sent are copied, and no memory is `ENOBUFS`.
- UNSOUND every plain `ptr::copy` over a page that a program may be writing
  (`PageBytes`, `PageRun::to_vec`, `KernelPages::alloc_copy`, `peek`, `poke`, `debug_rw`):
  with no reference there is no aliasing violation left, but the language also calls a plain
  read that races a write undefined, whatever the machine does.
  - Resolution: fixed. Those copies and fills are `hal::mem::copy_shared` and `fill_shared`:
    assembly (`REP MOVSB` and `REP STOSB`; on arm64 a call, from assembly, of the kernel's
    own `memcpy` and `memset`, whose loads and stores are assembly), whose reads and writes
    of memory are the machine's, as the copies to and from user addresses already were.
- UNSOUND sys/drm/src/gem.rs `with_page`, kernel/src/fs/shm.rs `deallocate`: a frame looked up
  and then used without the object's count of transfers held, so that a page-out between the
  two could free it (older than this change; needs a preemption of the length of a swap
  write).
  - Resolution: fixed: both hold `Object::io()` from before the lookup.
- BUG kernel/src/tests.rs `panthor_detaches_under_an_open_file`: the bus and its devices
  stayed in the tree with their RAM freed (and its two test model numbers were another
  test's: on arm64 that test attached the driver to freed pages, which is how it was seen);
  two of its three mask assertions could not fail; "no register is touched" looked at one
  register.
  - Resolution: fixed. Own model numbers; the bus is deleted from the tree before the RAM is
    freed; the ranges granted are counted before and after; the whole window is compared
    after the late requests and the close. That the driver's mapping and the test's are of
    different kinds, which only an emulator keeps in step, is said in the test.
- COMMENT sys/vm/src/object.rs `PageBytes::new`: its contract did not ask that no reference
  to the bytes be live, which `read` relies on. kernel/src/uaccess.rs `copy_in_raw`: its
  contract was stricter than its new caller keeps. `read_for_swap` took a short buffer
  silently. The module text of `sendfile.rs` still described lending.
  - Resolution: corrected, each.
- Checked and found correct: `sub`'s bounds (no overflow, zero lengths, one past the end);
  `over` (the buffer stays borrowed); the handle cannot leave the closure (the closure's type
  is general over its lifetime) and is neither `Send` nor `Sync`; every new `unsafe` block
  has its comment; the `Uio` implementations move and count what the slice versions did,
  with the same result on a fault part-way; read and write directions in the page cache, UFS
  and shared memory.

### The seventh review: the sixth review's fixes

A seventh review agent read what was written after the sixth review (`hal::mem::copy_shared`
and `fill_shared`, `SparePage` and `write_run`, the page-to-page copies, `sendfile`'s partial
copy, `Pixels::chunk`, the transfer counts in `with_page` and `deallocate`, the split of
`UfsFs::mount`, the test), on 2026-12-03, read-only. No memory-safety defect. Its fixes (the
wait for the spare page, `copy_page`, the call of the kernel's `memcpy` on arm64, the texts)
are a few lines each, are tested on both architectures, and were read by the lead alone.

- BUG sys/vm/src/object.rs `write_run`: with no memory and the spare page in another
  writer's hands, the run failed (`fsync` and `msync` gave `EIO` for what is not an I/O
  error), where before the change nothing in that path could fail for want of memory.
  - Resolution: fixed. The writer waits for the page (`SparePage::take` sleeps on a wait
    queue). Only a write that is itself part of a write through the page (a pager whose write
    comes back to `sync`, on the same thread) fails, with its run left dirty: it cannot wait
    for itself.
- BUG sys/vm/src/object.rs `page_filled`, `insert_filled_run`: the lost-race copy called
  `PageOps::access` inside `PageOps::access`. The kernel's takes no lock; the five test
  doubles hold a mutex around the closure and would deadlock (no test reaches it today).
  - Resolution: fixed (`copy_page`: one `access` ends before the next begins).
- COMMENT arch/hal/src/lib.rs: the contract forbade any live reference to the destination,
  which callers that copy into a `&mut [u8]` do not keep (soundly); the rule on overlap was
  not under `# Safety`.
  - Resolution: corrected: the one reference allowed is the one the pointer was made from,
    and the ranges do not overlap or the destination is the lower.
- COMMENT arm64's first `copy_shared` moved 16 bytes a turn where the kernel's `memcpy`
  moves 64: a cost on every copy-on-write fault.
  - Resolution: on the kernel's target it calls that `memcpy` (and `memset`) from assembly.
- COMMENT kernel/src/fs/ufs.rs `make_writable`: `Box::new(x.clone())` need not keep the copy
  off the stack.
  - Resolution: measured in the built test kernel: the frame is 1,088 bytes (it was 3,712).
- COMMENT the test: its count of granted ranges is the whole tree's (a hot-plug during the
  test would fail it); the late `VM_CREATE` shows something only with the scan of the window
  after it; the statics kept the freed addresses.
  - Resolution: the statics are cleared; the rest stands as said in the test.
- Checked and found correct: the assembly's operands, clobbers, flags and lengths (0, 1 to
  15, 16, and on) on both architectures; `SparePage` (one holder, its `&mut` tied to the
  holder); every `append_to` caller reserves; `read_for_swap`'s callers pass one page;
  argument order in each changed copy; `sendfile`'s slice (bytes, clipped, both holds
  dropped, the same bytes sent); `copy_region`'s loop; nothing waits for an object's
  transfer count, so holding it cannot stall; the mount's order of operations and error
  paths are as before; nothing reaches the test's RAM after it is freed.

## The eighth review: `sendfile` lends pages again

P11.5 closed the slice `sendfile` lent over a file's page by sending a copy. The copy cost
the `sendfile` component its bound (P11.7's first run, 1.291), so on 2026-12-03 the lead made
an mbuf that refers to pages give them by address (`mbuf::Seg::Pages`, a
`vm::object::PageBytes`) and lent the page again. A review agent that had written none of it
read the working tree, and then read the fixes. Nothing was built or run by it.

- BUG kernel/src/fs/ufs.rs, sys/vfs/src/pagecache.rs `room`, sys/vm/src/object.rs
  `drop_clean_behind`: a writer short of memory frees its file's clean pages behind it,
  taking the one transfer guard it counts for its own; `room`'s callers held none, so the
  guard counted was a loan's, and a lent page was freed under the mbuf that referred to it.
  - Resolution: fixed. A page `lend_page` lends has a hold of its own (`Inner::lent`), which
    every path that takes a page out of an object asks about; `room` takes the writer's guard
    and returns it; `drop_clean_behind` is given the guard it relies on.
- BUG (behaviour) sys/vm/src/object.rs: a lent page counted the whole object as under
  transfer, so one page unacknowledged stopped the reclaim of all of the file.
  - Resolution: fixed by the same per-page hold (FreeBSD wires the page alone).
- BUG sys/vm/src/object.rs `start_sync` (there before): pages were clean from `take_dirty`
  and lent only after it, with nothing holding them between.
  - Resolution: fixed (a guard across both).
- UNSOUND sys/mbuf/src/tests.rs: the test's pages lent a pointer made from a shared borrow as
  writable memory.
  - Resolution: fixed (a leaked allocation).
- COMMENT: `mref` said to live where, for pages, it may not; `Sync` for `Mbuf` and
  `PageRun`'s `Send` argued from reading only; the loans' entries never removed.
  - Resolution: corrected; an entry goes with its page.

### sys/mbuf/src/mbuf.rs
- Changed sites: `Node::seg`, `with_pages`, and the comments on `Sync`, `share`, `writable`
- Invariants: a `Pages` mbuf's `data .. data + len` lies within the `PageBytes` that
  `Pages::bytes` gave `with_pages` (cut to it; `share` and the trims only narrow it), which
  stays mapped, readable and writable while the `Arc<dyn Pages>` in each referring node
  lives. Such a node is always `M_EXT | M_EXTPG | M_RDONLY`: never writable, no slice of
  non-zero length is made over it, and `Node::seg` gives only `PageBytes`. Its `mref` is not
  counted on, may dangle, and is never dereferenced. Every other mbuf's data is inline or
  cluster storage that nothing writes while it is borrowed.
- Findings: those above

### sys/mbuf/src/chain.rs
- Changed sites: `first`, `Segments`
- Invariants: both follow only live nodes of the borrowed chain; `first` is empty for a head
  of pages, and `pullup` moves bytes into an mbuf of its own before lending a slice.
- Findings: none

### sys/mbuf/src/tests.rs
- Changed sites: the test `Pages`
- Invariants: it lends a leaked boxed slice by the pointer made from its one exclusive
  reference, which also makes its `Send` and `Sync` sound.
- Findings: that above

### sys/vm/src/dma.rs
- Changed sites: `copy_from_page`
- Invariants: the range is checked without overflow; the source may change, so it is copied
  only by `hal::mem::copy_shared`, into the buffer's own memory.
- Findings: none

### sys/vm/src/object.rs
- Changed sites: `PageRun::page_bytes`, and the lifetime of a run's pages
- Invariants: a run's pages are its object's, held by `Arc` (so `truncate` and `collapse`
  keep them). They stay allocated either because the run counts in `io` (reclaim, swap-out
  and `free_range` stand off; `drop_clean_behind` discounts the caller's one guard), or, for
  `lend_page`, because someone besides `Inner::lent` holds that page's `Arc<()>`. A hold
  begins only under the object's lock, on a page present and not on its way out; every path
  that takes a page out of an object others hold asks under that lock, or never picks a held
  page; a count of 1 is followed by an acquire fence matching the last holder's release.
- Findings: those above

## The ninth review: mapped heap blocks kept for reuse

Since `67480980` every heap request over 8 KiB is mapped page by page, and every free unmaps
and shoots down; a TLS record, over four pages, paid that twice. On 2026-12-03 the lead made
`kmem` keep a few freed blocks of each size up to 64 KiB (FreeBSD's `malloc` serves those
sizes from its zones' buckets). A review agent that had written none of it read the change.
Nothing was built or run by it. No memory-safety defect.

- BUG (test code) kernel/src/stress.rs, kernel/src/tests.rs: counts of free pages and of
  kernel addresses did not allow for kept blocks.
  - Resolution: fixed (`kmem::flush` before each count).
- BUG kernel/src/mm/heap.rs `heap_reclaim`: the last resort of a fault short of memory did
  not give the kept blocks up.
  - Resolution: fixed.
- COMMENT: `trim` could be refilled for good by concurrent frees; a `SAFETY` comment named
  `free` for `unmap_later`.
  - Resolution: fixed. As said: the periodic heap trim leaves the kept blocks (4.2 MiB at
    most); a use after free of such a block no longer faults.

### kernel/src/mm/kmem.rs
- Changed sites: `free`, `unmap_later`, `trim`
- Invariants: a block from `alloc` is mapped read and write, page-aligned, a multiple of
  4096 long, and holds anything (zeroing is the global allocator's `alloc_zeroed`). Given to
  `free` with its size, it has one owner: a slot of `KEPT`, in the list of its size, moved in
  and out only under that leaf lock; or the pending list. A kept block stays mapped as it
  was. A block queued is at least one mapped page and no one's, so its first bytes hold the
  list's node; the list is push and take-all only.
- Findings: those above

### kernel/src/mm/heap.rs
- Changed sites: `reclaim`, `heap_reclaim`, `heap_trim` (safe calls within)
- Invariants: `PageSource`: mapped blocks come from and go back to `kmem` with the same
  page-rounded size, are the caller's alone between, and are not promised zeroed; giving up
  the kept ones only moves blocks already free.
- Findings: those above


## The tenth review: clustered swap-in

On 2026-12-03 a fault on a swapped page came to read the pages around it too, into fresh pages
in one transfer, and a page read back to keep its slot until written (SWAP.md). A review agent
that had written none of it read the change in two rounds. Nothing was built or run by it. No
memory-safety defect; in the logic, both rounds found:

- BUG `Object::insert_filled_run`: bytes copied into a page that held its slot left the slot
  standing, so that the old bytes would come back after an eviction.
  - Resolution: fixed; a test.
- BUG, older: a shadow folding into the object below let that object's page hide the shadow's
  newer one out on swap; a shared object cut or zeroed with a page on its way out could keep
  it; `page_here_or_swapped` and the walk down a chain took two looks, between which a page
  could come back and be missed.
  - Resolution: fixed; a test of the first.
- BUG: `swap_in` reported an I/O error when the page had only moved; `swapoff` could leave a
  slot behind; a test checked nothing.
  - Resolution: fixed.
- COMMENT: infallible allocations in `FreshPages::alloc`; slots on a closing device counted as
  room; a `SAFETY` comment that did not name `swapoff`.
  - Resolution: fixed. As said: the maps of swapped and kept pages allocate under the object's
    lock, as `swap_out_done` did before.

The fixes after the second round are the lead's, tested.

### kernel/src/swap.rs
- Changed sites: `read`, `read_pages` (`Sleepable::assume`)
- Invariants: `write` is called only by the page daemon, a thread that may sleep. `read` and
  `read_pages` are called only through `Object::swap_in`, from a thread resolving a fault or
  looking up a page (the map unlocked; tmpfs vnode operations among them, holding at most
  sleepable vnode locks and the object's `io` count), or from `swapoff`. No spin lock or
  object lock is held, and `TABLE` is released before any transfer. The token does not leave
  the call, and every transfer `read_pages` starts is waited for before it returns or moves to
  the next device. The buffers' lifetime rests on `FreshPages` and `FreshSlice`.
- Findings: those above

### sys/vm/src/object/tests.rs
- Changed sites: `unsafe impl PageOps for Memory` (`page_ptr`)
- Invariants: host tests only. The address lent is the page's heap box, which does not move
  from allocation to `free` and covers the page; lent pointers are used only while the page is
  allocated, and no `access` reference to the same page is formed while one is still to be
  used (no test does).
- Findings: those above

## The review of the shrink change (2026-12-05)

A review agent (Claude Sonnet 5.5) read the change that made cut-off pages leave every mapping
(`Object::cut`, `PageOps::unmap`), twice: the first round found 5 defects (one of them old: a
`ftruncate` of an unmapped shared memory object could free frames a `pread` was copying from), a
forged `Sleepable`, and smaller points; the second found a regression in a fix (UFS throwing away
zeroed pages that had to reach the disk), a lost fence and a hole punch that could do nothing.
Fixed, tested, the second round's fixes read by the lead alone. Left as they are: `revoke_all`
may drop a last `Arc` of an address space under the file's lock; a clean page the page daemon has
taken and not yet unmapped is not seen by a cut that runs meanwhile; and `lend_page` on a pager
file still hands out a page held past the end without looking at the end.

### kernel/src/mm/space.rs

- Changed sites: `unsafe impl PageOps for KernelPages` (`unmap`)
- Invariants: `unmap` forwards the caller's `Sleepable` to `revoke_all`, which takes each map's
  lock and flushes before it returns. `revoke_all`'s callers (the page daemon, the copy-on-write
  fault of a shared shadow, an object cut short) hold no map lock.
- Findings: those above, resolved

### sys/vm/src/object.rs

- Changed sites: `unsafe trait PageOps` (`unmap` and its place in the contract)
- Invariants: pages cut from a held object leave it under its lock, are unmapped through
  `PageOps::unmap`, then freed; one a transfer or a loan may still reach is kept as an orphan,
  freed when the last transfer's guard goes and no loan holds it, or with the object. This
  replaces "`truncate` keeps pages of an object others hold" in `PageRun`'s invariant: the run's
  `io` count or its loan now keeps the frame. A loan found over is followed by an acquire fence.
- Findings: those above, resolved

### sys/vm/src/object/tests.rs

- Changed sites: `unsafe impl PageOps` for `Frames` and `Memory` (a no-op `unmap`), the token
  helper `sleeper`; the access counter is gone
- Invariants: host doubles with no page tables; `sleeper` on a host test thread. `Frames::free`
  does nothing, so no test with it would catch a frame freed early.
- Findings: none

### sys/vm/src/map/tests.rs

- Changed sites: a no-op `unmap` on the host `PageOps` doubles, the token helper `sleeper`
- Invariants: no page tables, the double that lends addresses included; a host thread may sleep.
- Findings: none

### sys/vfs/src/tests.rs

- Changed sites: a no-op `unmap` on `HeapPages`, which has no page tables and lends no address
- Findings: none

### sys/drm/src/tests.rs

- Changed sites: a no-op `unmap` on `HeapPages` (no page tables, no lent address)
- Findings: none

### drivers/gpu/arm/linlondp/src/card_tests.rs

- Changed sites: a no-op `unmap` on `HeapPages` (no page tables, no lent address)
- Findings: none

## The review of promotion (2026-12-05)

One review agent (Claude Sonnet 5.5), by reading only, over user superpage step 3 and the
whole-block change that followed the reservations' second round: `PageTable::promote` and the
tables it sets aside (`lib/cpu/pt`), `AddressSpace::promote` and the fault paths, `Table::full`,
`flush_range` on arm64. It found no memory-safety defect and no false safety claim. Established:
every writer of a user table holds the space's map lock, so nothing changes a table between its
large entry and the flush after which it is set aside; a large leaf made by promotion always has
a table set aside for its demotion; promotion adds no rights; the lock order (object, a block's
slot, then the queue or the physical allocator) is nowhere reversed. Noted: on x86 a CPU
acknowledges a full flush before it reloads, so its speculative walk can still meet the old
table when its first word is rewritten (not present either way; FreeBSD acknowledges first too);
on arm64 a kernel access to user memory that may not fault, made while another CPU is between
break and make, would fail as it would for a page just revoked. Closed after the review: such a
fault looks the address up again under the tables' lock and retries if it is mapped
(FreeBSD's `pmap_fault`; that change was not reviewed by a second reader).

### arch/aarch64/src/mmu.rs

- Changed sites: `flush_range` (new)
- Invariants: TLB invalidation changes no memory; the operand is bits 55 to 12 of the address
- Findings: none

## The review of the reservations (2026-12-05)

Two rounds by review agents (Claude Sonnet 5.5) of the code that gives anonymous memory its pages
from 2 MiB reservations (`sys/vm/src/object/reserv.rs`).

The first read a design in which a claimed frame was an ordinary page from then on. It found no
frame in two places or lost; it found `PageOps`'s contract not covering the new methods, an
allocation on the exit path, the page daemon not seeing what it had reclaimed, a stale comment,
disagreeing counts, a reclaim order unlike FreeBSD's, reservations on `tmpfs` files and a test
that did not test zeroing. Measurement then showed that design pinned every block it touched, and
the lead rebuilt it: reservations found by physical block, freed frames returned to them.

The second round read the rebuilt code. It found no memory-safety defect; it found full
reservations being broken first by reclaim, an object's stale note of a freed block able to claim
from its later reservation of the same block, an allocation on the free path, a stale contract and
comments, `unclaim` being safe, a table spanning the holes in physical memory, an object's name
being its address, and an indentation slip. All fixed by the lead, with host tests for the first
two; the fixes were not reviewed again. Left: a `SpinLock` holder allocating a user page, if there
is one, would reclaim with interrupts off, as `reclaim_clean` there already would; the paging
thresholds do not count reserved frames as free (the daemon takes them back first when it wakes).

After the second round the lead changed a reservation's block to stay one buddy allocation while
it lasts (`release_block` for one emptied, `split_block` under the block's lock as one breaks,
before a free of its claimed frames can find no reservation): taking and returning 512 single
pages was 4% of `exec`'s time. Reviewed with promotion, above. Its lock order was checked
before reservations went on by default: a block's slot lock, then the reservation queue's or the
physical allocator's (`split_block`); `reclaim` lets the queue go before it takes a slot, an
emptied block is freed after its slot is let go, `covers` takes no lock, and the physical
allocator's lock, private to `kernel/src/mm/mod.rs`, is held over no call into a reservation.

### sys/vm/src/object.rs

- Changed sites: `unsafe trait PageOps` (`reserve_block`, `reservations`, `claim`,
  `release_reserved` and their place in the contract), `insert_reserved`'s call of `claim`
- Invariants: a block `reserve_block` returns is `PAGES` aligned allocated frames nothing else
  holds; `claim` and `release_reserved` are unsafe and act only on unused frames; `claim` writes
  the whole frame before it is inserted anywhere. `reservations` names one table, this memory's
  alone, and `free` passes every page through its `unclaim`.
- Findings: those above, resolved

### sys/vm/src/object/reserv.rs

- Changed sites: `unsafe fn Table::unclaim`; the calls of `release_reserved` in `break_if` and in
  `claim_reserved`'s lost race (the file is new)
- Invariants: while a block has a reservation, a frame is claimed exactly while its bit is set;
  bits change under the block's lock. `break_if` takes the reservation out under that lock and
  releases only the clear bits' frames; `unclaim` takes only a page being freed, and says to
  release the whole block only when it has forgotten the reservation with no bit set. Lock order:
  an object's lock, a block's, the queue's; the queue's lock is let go before a block's is taken
  from it. The queue is a list through the places and never allocates.
- Findings: those above, resolved

### sys/vm/src/object/tests.rs

- Changed sites: the test `PageOps` (`free`'s `unclaim`, `claim`, `release_reserved`)
- Invariants: panics on a frame claimed or released twice, or in two places; frames are numbers
  with a boxed page each.
- Findings: none

### kernel/src/mm/space.rs

- Changed sites: `KernelPages` (`reserve_block`, `reservations`, `free`'s `unclaim`, `claim`,
  `release_reserved`)
- Invariants: `claim` zeroes the whole frame or copies the whole of a live page into it through
  the direct map, on a frame its caller alone knows of. `free` takes only an object's unmapped
  page; one a reservation keeps is not freed to the buddy allocator. `release_reserved` frees a
  run of unused frames once. `user_page` takes reservations back only with preemption enabled. A
  test kernel panics on a page freed to the buddy allocator while a reservation covers it.
- Findings: those above, resolved

### kernel/src/mm/mod.rs

- Changed sites: `reservation_table`
- Invariants: the pointer is null or the table `reservations_from_env` leaked, stored once with
  release ordering and never freed.
- Findings: none
