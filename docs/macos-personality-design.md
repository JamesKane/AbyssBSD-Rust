# macOS Applications and Games (Darwin / XNU Personality)

- Status: **Exploratory / Non-committed Forward Design**. A high-level architectural assessment for running unmodified 64-bit macOS applications and games on AbyssBSD, and for developing Cocoa applications on it, positioned as a third compatibility personality alongside [LINUXULATOR.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/LINUXULATOR.md) (`Abi::Linux64`) and [WINDOWS-GAMES.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/WINDOWS-GAMES.md) (`Abi::Nt64`).
- Date: 2026-11-24; revised 2026-11-30 (target release, on-device development, languages, exclusions)
- Scope: applications and games built for **macOS 14 (Sonoma) or earlier**, written in **C, C++, Objective-C (including Objective-C++), or Swift**, and **development of Cocoa applications on the AbyssBSD machine itself**; excluding all Apple digital rights management and cloud APIs (§1.2). This covers an in-kernel Darwin/XNU 64-bit personality on `x86_64` and `aarch64` (Mach IPC/ports, Mach traps, XNU BSD syscall edge translation, commpage, `ulock`/`workqueue`/`kevent_qos`, `IOSurface`), the user runtime (Mach-O loader, `dyld`, the C++ runtime, Objective-C and Swift ABIs, `libSystem`, `libdispatch`, Metal-to-Vulkan translation, Foundation, AppKit (minimal for games first, then the wider Cocoa surface), CoreAudio/GameController over Wayland/`sound(4)`/`evdev`), the developer toolchain and SDK, and immutable runtime bundles.
- Inputs: [LINUXULATOR.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/LINUXULATOR.md), [WINDOWS-GAMES.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/WINDOWS-GAMES.md), [VISION.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/VISION.md), [ADR-0005](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0005-monolithic-static-kernel.md), [ADR-0007](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0007-license-and-clean-implementation.md), [ADR-0011](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0011-performance-parity.md), [ADR-0014](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0014-performance-parity-per-component.md), [Otorongo](file:///home/jkane/Projects/desktop/Otorongo/README.md) and its [personality bridge](file:///home/jkane/Projects/desktop/Otorongo/docs/PERSONALITY-BRIDGE.md), and Apple's published Darwin/XNU interfaces.

> [!IMPORTANT]
> **The honest headline:** Unlike Linux (standardized POSIX/ELF + Mesa) and Windows (where DXVK, vkd3d-proton, FAudio, and decades of Win32 compatibility work exist), **running macOS GUI apps and Metal games on a non-Apple OS is largely greenfield.** AbyssBSD has a major structural advantage at the kernel layer—XNU's BSD half is FreeBSD's cousin, and in-kernel Mach IPC avoids Darling's userspace-server bottleneck—but the *userland mountain* (Metal → Vulkan + shader translation, Objective-C/Swift frameworks, and AppKit/CoreGraphics) is substantially larger than Windows's. A viable design must therefore sequence the problem: **CLI/Darwin tools and the command-line toolchain first, then game-viable Cocoa + Metal (and Vulkan-passthrough), then Cocoa desktop applications and building them on device.** All three are goals of this design; SwiftUI is not yet one (§10 Q8).

---

## 1. Goals and Non-goals

### 1.1 Goals

| # | Goal | Why |
|---|---|---|
| G1 | **Unmodified 64-bit Mach-O binaries built for macOS 14 or earlier run on `x86_64` and `aarch64`**: universal ("fat") and single-slice binaries from direct downloads, Steam/GOG/itch.io, and CLI toolchains | Matches AbyssBSD's 64-bit dual-ISA model ([VISION.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/VISION.md)) |
| G2 | **In-kernel Mach + BSD semantics, no hot-path server**: Mach ports, port rights, `mach_msg`/`mach_msg2`, `ulock`, `workqueue`, and XNU BSD syscalls live in the kernel (`sys/mach` + `kernel/src/darwin/`), avoiding a `darlingserver` bottleneck | Mirrors `WINDOWS-GAMES.md` G3 (`sys/ntobj`); leverages AbyssBSD's native `kqueue`, `umtx`, `sysctl`, and `dma-buf` |
| G3 | **Zero cost to native FreeBSD processes**: `Abi::Darwin64` is a fourth variant on `Process`'s `Abi` enum, gated behind `feature = "darwin64"`, with zero overhead on `FreeBsd64` hot paths | [ADR-0005](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0005-monolithic-static-kernel.md), [ADR-0011](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0011-performance-parity.md) |
| G4 | **Games before general Cocoa applications**: first the small Cocoa/AppKit/CoreAudio/GameController/Metal surface that cross-platform game engines (Unity, Unreal, Godot, SDL2/3, Feral/Aspyr ports) call, then the wider Cocoa surface (§7.1). This is an order of work, not a limit on scope | Reaches real graphical workloads years before the full Cocoa surface exists |
| G5 | **Immutable versioned bundles + per-app isolation**: reuse the bundle/manifest/jail architecture from [WINDOWS-GAMES.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/WINDOWS-GAMES.md) §8 for macOS `.app` bundles | Prevents framework updates from regressing working titles |
| G6 | **Clean provenance**: BSD-2-Clause throughout AbyssBSD-authored code: Rust for the kernel, loader, and native services; Swift for the frameworks taken from Otorongo (§7.3); assembly, C, or Objective-C where the Apple ABI demands it. Anything beyond Rust is a proposal that needs its own ADR (this repository's language rules, ADR-0002 and ADR-0003, are written for its Rust code, and ADR-0026 had to amend ADR-0002 for `desk/`); no GPL code consulted; explicit policy decision on Apache-2.0 and APSL-2.0 upstream Darwin components (§8) | [ADR-0007](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0007-license-and-clean-implementation.md) |
| G7 | **No silent stubs**: unimplemented Mach traps, BSD syscalls, or ObjC selectors fail explicitly and log once via `crate::firstuse` | Matches `LINUXULATOR.md` and `WINDOWS-GAMES.md` G8 |
| G8 | **Cocoa development on device**: edit, build, sign (ad hoc), run, debug, and test a Cocoa application on the AbyssBSD machine, with no Mac and no Apple account in the loop. This goal means a macOS 14 (Mach-O) build; Otorongo's native Swift build is a second, earlier path (§5.4) | A platform for developing Cocoa software, not only for running it |
| G9 | **Four languages, as peers**: C, C++, Objective-C (and Objective-C++), and Swift, including mixed-language targets, at both run time and build time | These are the languages Cocoa applications and game engines are written in |
| G10 | **Follow the retired release, not the current one** (§1.3) | A target Apple has stopped changing can be finished |

### 1.2 Non-goals

#### Permanent exclusions: Apple digital rights management and cloud APIs

These are out of scope in every phase:

- **FairPlay**: Mac App Store encrypted binaries (`LC_ENCRYPTION_INFO_64`, which need Apple keys to decrypt) are rejected at load time with a clear diagnostic. FairPlay media streaming (content key sessions) is excluded too.
- **App Store commerce and entitlement checks**: StoreKit, App Store receipt validation, DeviceCheck / App Attest.
- **Apple accounts and cloud services**: Apple ID and Sign in with Apple, iCloud (documents, key-value store, iCloud Keychain), CloudKit, Apple Push Notification service, Game Center, and frameworks that front an Apple-hosted service (for example MusicKit, WeatherKit, and MapKit's Apple-served maps).
- **Apple's developer services**: Developer ID signing, notarization, provisioning profiles, TestFlight, and App Store submission.

An excluded API must not stop an app from launching when the app merely links its framework. The runtime bundle therefore carries these frameworks and their symbols. Each call fails with the result the real API documents for an unavailable service or a signed-out user, where one exists, and otherwise with an explicit error. Either way it logs once (G7). Nothing reports a purchase, an entitlement, or a sync as successful.

The exclusion covers **Apple's** mechanisms. A third-party application's own protection or online service is ordinary application code. It is neither excluded nor promised to work.

#### Other non-goals

- **Releases newer than the ceiling** (§1.3): a binary whose minimum OS version is above it is rejected with a diagnostic.
- **`arm64e` Pointer Authentication (PAC) binaries**: Apple reserves `arm64e` for its own system binaries and frameworks. Third-party macOS apps and games ship standard `arm64` (and/or `x86_64`) slices; `arm64e` slices are out of scope unless hardware PAC is present and explicitly enabled later.
- **32-bit macOS (`i386`, `ppc`)**: Apple itself dropped 32-bit in macOS 10.15 (Catalina, 2019), aligning cleanly with AbyssBSD's 64-bit-only rule.
- **Cross-ISA execution (`x86_64` macOS binaries on `aarch64`, or `arm64` on `x86_64`) in v1**: Rosetta-style binary translation is a separate orthogonal layer, same as `WINDOWS-GAMES.md` §1.2. (*Building* a slice for the other ISA is a compiler feature and is not affected.)
- **IOKit kernel extensions (`.kext`) or DriverKit system extensions**: no Apple kernel drivers are ever loaded. Userland IOKit queries (`IOServiceMatching`, HID, GPU/display properties) are answered by user/kernel shims over native AbyssBSD subsystems.
- **iOS, iPadOS, watchOS, tvOS, and visionOS**: neither running nor building for them, including their simulators and Mac Catalyst.

#### Deferred (not excluded, not yet scheduled)

SwiftUI (§10 Q8), WebKit, a local-only Keychain (needed by many applications; hardware-backed Touch ID is a separate matter), and MetalFX upscaling.

### 1.3 Target Release Policy

**The ceiling is the newest macOS major release that Apple has stopped servicing.** The personality does not chase the current release.

- **Today the ceiling is macOS 14 (Sonoma).** Its last release listed on [Apple's security releases page](https://support.apple.com/en-us/100100) is 14.8.9 (August 2026). As of 2026-11-30 Apple is updating macOS 15, 26, and 27.
- **"Up to 14"** means a binary runs if its declared minimum OS (`LC_BUILD_VERSION` `minos`, or the older `LC_VERSION_MIN_MACOSX`) is 14.x or lower. The SDK it was built with does not decide this: an app built with a newer SDK that still deploys to 14 is in scope. Weak-linked symbols newer than the ceiling resolve to null, and `@available` checks answer for the presented version.
- **Presented identity**: Darwin processes see the final macOS 14 release consistently in `sysctl` (`kern.osproductversion`, `kern.osrelease` = Darwin 23.x; confirm the exact number for the final release at D0), `uname`, `SystemVersion.plist`, and framework availability checks. Native FreeBSD processes see no change.
- **Build baseline**: the macOS 14 API surface. The 14.5 SDK that shipped with [Xcode 15.4](https://developer.apple.com/support/xcode/) (Swift 5.10) is the *reference point for API coverage*, not something we redistribute (§8). A newer Swift compiler that can still deploy to macOS 14 is allowed, but each runtime bundle pins one version: spike C found the compiler must match the macOS standard library's binary modules exactly (rebuilding from textual interfaces is untested).
- **Moving the ceiling**: when Apple stops servicing macOS 15, it becomes the next candidate. Apple publishes no end dates; third-party estimates put this around autumn 2027. A move is a deliberate step with its own ADR, API gap survey, and new runtime bundle. It is not automatic, and older bundles stay available for rollback (G5).

---

## 2. Reality Check: Why macOS Differs from Linux & Windows

Prior art in this space—chiefly **Darling** (Linux) and **ravynOS/Airyx** (FreeBSD)—reveals where the real difficulty lies:

| Layer | Linux (`Abi::Linux64`) | Windows (`Abi::Nt64`) | macOS (`Abi::Darwin64`) |
|---|---|---|---|
| **Kernel ABI gap** | Small (POSIX/ELF; `epoll`→`kqueue`, `futex`→`umtx`) | Medium-High (NT objects, wait-all, handles, sections) | **Medium** — BSD half is FreeBSD's cousin (`kqueue`, `sysctl`, `umtx`), *plus* Mach IPC/ports (`sys/mach`) |
| **Calling convention gap** | None (SysV) | High on `x86_64` (MS ABI vs SysV thunks) | **Minimal** (SysV AMD64 / AAPCS64; minor `arm64` variadic & `x18` quirks) |
| **Executable & runtime ABI** | ELF + C/C++ | PE + C/C++ + COM | **Complex** — Mach-O, Universal/Fat, `dyld` shared cache, ObjC 64-bit non-fragile ABI, Swift 5+ ABI |
| **Graphics translation** | Native Mesa Vulkan/GL | Mature (DXVK, vkd3d-proton → Vulkan) | **Greenfield** — Metal → Vulkan (`Indium`/`Iridium` are early); runtime MSL compilation has *no* mature open-source SPIR-V compiler |
| **GUI / System frameworks** | Standard Wayland/GTK/Qt | Wine exists (massive, mature) | **Mostly unbuilt** — Apple's are closed-source. Otorongo, our own desktop, has a first AppKit and CoreGraphics in native Swift (§7.3); GNUstep/Cocotron cover only a fraction |

### AbyssBSD's Structural Advantages Over Darling (on Linux)
1. **Native BSD primitives**: XNU's BSD layer shares heritage with FreeBSD. `kqueue`/`kevent64`, `sysctl`, BSD sockets, `posix_spawn`, and `umtx` map far more directly onto AbyssBSD than onto Linux's `epoll`/`futex`/procfs.
2. **In-kernel Mach IPC (`sys/mach`)**: Darling had to build `darlingserver` (a userspace daemon, analogous to `wineserver`) because Linux will not merge Mach port tables. AbyssBSD owns its kernel and can put Mach ports, port sets, and `mach_msg2` directly in `sys/mach` with zero server-process round trips.
3. **Shared personality infrastructure**: `LINUXULATOR.md` and `WINDOWS-GAMES.md` already introduce the exact kernel seams `Darwin64` needs: `Process::abi`, VFS `altroot`, case-insensitive `namei` lookup, `imgact_binmisc`, mapping-origin syscall dispatch, `shared_page` timehands, `sys/drm` + `dma-buf`, and `sound(4)` native streams.

---

## 3. Architectural Overview

```mermaid
flowchart TB
    subgraph User["macOS Process Address Space (Abi::Darwin64)"]
        App["Mach-O App / Game (.app bundle)<br/>ObjC / Swift / C++ / Metal / Vulkan"]
        Frameworks["Darwin Runtime Bundle (read-only)<br/>dyld · libSystem · libc++ · libobjc · libdispatch · libswiftCore<br/>Foundation · Metal (→Vulkan) · AppKit (minimal first) · CoreAudio · GameController"]
        Thunks["Thin Native Bridge (libdarwinrt.so)<br/>Reflected syscalls · Wayland · Vulkan loader · sound(4) · evdev/hid"]
    end

    subgraph Kernel["AbyssBSD Kernel (feature = 'darwin64')"]
        Dispatch["Dual-ABI Syscall & Trap Seam<br/>FreeBSD ELF mappings → Native SYSENT<br/>Mach-O mappings → XNU BSD / Mach / Machdep"]
        Mach["sys/mach (host-tested crate)<br/>Tasks · Ports & Rights · Port Sets · mach_msg2 · Semaphores"]
        DarwinGlue["kernel/src/darwin/<br/>ulock→umtx · kevent_qos→kqueue · workqueue · IOSurface→dma-buf · Commpage"]
        Native["Native AbyssBSD Subsystems<br/>sys/vfs (altroot + case-insensitive) · sys/vm · sys/event · sys/umtx · sys/drm · sound(4)"]
    end

    App --> Frameworks
    Frameworks --> Thunks
    Frameworks -->|"XNU syscall / svc #0x80"| Dispatch
    Thunks -->|"FreeBSD syscall / svc #0"| Dispatch
    Dispatch --> Mach
    Dispatch --> DarwinGlue
    Mach --> Native
    DarwinGlue --> Native
```

---

## 4. The Darwin / XNU Kernel Personality (`Abi::Darwin64`)

### 4.1 `Process` Personality & Dual-ABI Address Space

`Abi` in `kernel/src/proc.rs` adds a fourth variant:

```rust
pub(crate) enum Abi {
    FreeBsd64,
    #[cfg(feature = "linux64")]
    Linux64(Arc<LinuxProcData>),
    #[cfg(feature = "nt64")]
    Nt64(Arc<NtProcData>),
    #[cfg(feature = "darwin64")]
    Darwin64(Arc<DarwinProcData>), // Mach task port, IPC space, workqueue, commpage
}
```

Just like `Abi::Nt64`, a macOS graphical process hosts both **Mach-O code** (the app and Darwin frameworks) and **native FreeBSD ELF code** (`libdarwinrt.so`, Mesa's Vulkan driver, `libwayland-client`, FreeBSD `libc`) in the same address space so GPU and Wayland calls never cross a process boundary:

- **`x86_64` syscall discrimination**: Both FreeBSD and XNU execute `syscall` with the number in `rax`. We reuse `WINDOWS-GAMES.md` §4.2's **per-mapping origin** (`Native` vs `Darwin`) tracked in `sys/vm`: syscalls from native mappings hit FreeBSD's `SYSENT`; syscalls from Darwin mappings hit XNU dispatch, which decodes XNU's class bits in `rax`:
  - `0x2000000 | nr` → **BSD syscall** (returns value in `rax`, error in `rax` with `CF=1`, matching FreeBSD's carry-flag convention!).
  - `0x1000000 | nr` → **Mach trap** (returns `kern_return_t` in `rax`, `CF=0`).
  - `0x3000000 | nr` → **Machdep trap** (e.g., `thread_fast_set_cthread_self` for `GSBASE`).
- **`aarch64` syscall discrimination**: Cleanly separated in hardware!
  - FreeBSD uses `svc #0` with syscall number in `x8`.
  - XNU uses **`svc #0x80`** with syscall number in **`x16`** (positive = BSD syscall, negative = Mach trap, `x16 == -2147483648` / special = Machdep). The exception vector separates them in a single comparison on `ESR_EL1.ISS`.
- **Thread-Local Storage (TLS)**:
  - `x86_64`: FreeBSD userland uses `FSBASE`; Darwin `libpthread` uses `GSBASE` (no conflict, identical to `Abi::Nt64`).
  - `aarch64`: FreeBSD userland uses `TPIDR_EL0`; XNU stores the pthread TSD pointer in **`TPIDRRO_EL0`** (read-only at EL0, written by kernel on `thread_set_tsd_base`). Zero conflict with FreeBSD!
  - **`x18` on `aarch64`**: Apple's ARM64 ABI reserves `x18` as a platform register (like Windows on Arm). Native FreeBSD libc may clobber `x18`, so `libdarwinrt.so` thunks save/restore `x18` across the boundary.

### 4.2 The ARM64 16 KiB Page Size Problem

Apple Silicon enforces a **16 KiB** virtual page size (`0x4000`), whereas AbyssBSD on `aarch64` runs with **4 KiB** pages (`0x1000`):
- **Good news**: Running 16 KiB-aligned Mach-O binaries on a 4 KiB hardware kernel is *tractable* (unlike the reverse). Every 16 KiB Mach-O segment (`__TEXT`, `__DATA`, `__LINKEDIT`) maps cleanly onto four 4 KiB pages.
- **Required personality rules on `aarch64`**:
  1. Report `vm_page_size = 16384` and `vm_page_shift = 14` in the commpage and `sysctl` (`hw.pagesize`).
  2. Round all Darwin `mmap`, `mach_vm_allocate`, `mach_vm_protect`, and `mach_vm_deallocate` addresses/lengths to 16 KiB boundaries.
  3. Enforce 16 KiB alignment in `dyld` / Mach-O segment mapping.

### 4.3 System Call Placement (Kernel vs. Reflected)

Adopting `WINDOWS-GAMES.md` §4.3's placement model in `lib/darwin-abi` (host-tested, zero `unsafe`):
- **Kernel**: hot-path and cross-process primitives (`mach_msg` / `mach_msg2`, port/task/thread/VM traps, `ulock_wait`/`ulock_wake`, `kevent64`/`kevent_qos`, `workqueue`, BSD file/socket/process syscalls, `IOSurface` ioctls).
- **Reflected**: cold or process-local calls routed back to `libdarwinrt.so` in userspace (exotic `sysctl`s, `csops` code-signing queries, `necp` network policy stubs, `sandbox_ms` / Seatbelt policy stubs).
- **Unimplemented**: returns `ENOSYS` / `KERN_NOT_SUPPORTED` and logs once via `crate::firstuse`.

### 4.4 `sys/mach`: In-Kernel Mach Microkernel Primitives

A standalone, host-testable crate (`sys/mach`, sibling to `sys/ntobj`) implementing the exact subset of Mach that Darwin userland actually requires:
- **Tasks & Threads**: lightweight wrappers referencing AbyssBSD's `Process` and `UserThread`, exposing `task_self_trap`, `thread_self_trap`, `task_for_pid` (restricted by credentials), and Mach thread state inspection.
- **IPC Space & Mach Ports**: per-task port name table mapping `mach_port_name_t` → capability rights (`SEND`, `SEND_ONCE`, `RECEIVE`, `DEAD_NAME`, `PORT_SET`), with reference counting, death notifications (`MACH_NOTIFY_DEAD_NAME`), and kernel-enforced port transfer.
- **`mach_msg` & `mach_msg2`**: in-kernel synchronous/asynchronous message queues supporting inline payloads, **port right descriptors** (passing capabilities between processes), **out-of-line (OOL) memory descriptors** (backed by copy-on-write VM object slices in `sys/vm`), and audit/security trailers.
- **Mach Semaphores & Clock Services**: `semaphore_wait`/`semaphore_signal` over `sys/sched` sleep queues; `mach_wait_until` over kernel timers.

### 4.5 XNU BSD Subsystem Mapping

| XNU / Darwin Primitive | AbyssBSD Backing Engine | Notes |
|---|---|---|
| **`__ulock_wait` / `__ulock_wake`** (`os_unfair_lock`, `pthread_mutex`) | `sys/umtx` | Direct semantic match (`UL_COMPARE_AND_WAIT`, `UL_UNFAIR_LOCK` with owner-tid PI) |
| **`kevent64` / `kevent_qos`** | `sys/event` (`kqueue`) | Adds 64-bit `udata`/ext fields and QoS priority hints onto native `kqueue` |
| **`bsdthread_*` / `workq_kernreturn`** (Grand Central Dispatch) | `UserThread` + `sys/sched` | Kernel-managed worker thread pool scaling for `libdispatch` queues |
| **Commpage** (`0x7fffffe00000` x86_64 / `0x0000000fffffc000` arm64) | `kernel/src/shared_page.rs` | Read-only page fed from existing `Timehands` for lockless `mach_absolute_time()` & CPU caps |
| **Case-insensitive paths & `/compat/darwin`** | `sys/vfs` (`altroot` + case flag) | Reuses `LINUXULATOR.md` §6 (`altroot`) and `WINDOWS-GAMES.md` §6 (folded-name index) |
| **Extended attributes & `getattrlist`** | `sys/vfs` extattrs + `stat` | Resource forks (`com.apple.ResourceFork`), Finder info, creation time (`birthtime`) |
| **`IOSurface`** | `sys/drm` + `dma-buf` / `shm` | Cross-process zero-copy GPU/compositor surfaces mapped directly to `dma-buf` |
| **Mach Exceptions** (`EXC_BAD_ACCESS`, `EXC_CRASH`) | `kernel/src/signal/` seam | Delivered to task/thread exception port if registered, else BSD signal frame |

---

## 5. Loader, Language Runtimes & System Services

### 5.1 Mach-O Parsing & Launch (`lib/macho` + `darwinrun`)
- **`lib/macho`** (host-tested, `no_std`, zero `unsafe`): parses 64-bit Mach-O headers, Universal/Fat archives (selecting the host ISA slice), `LC_SEGMENT_64`, `LC_MAIN`, `LC_LOAD_DYLIB` / `LC_LOAD_WEAK_DYLIB` / `LC_RPATH`, `LC_DYLD_CHAINED_FIXUPS`, `LC_DYLD_EXPORTS_TRIE`, and `LC_CODE_SIGNATURE` (parsed/ignored for execution, while `LC_ENCRYPTION_INFO_64` with `cryptid != 0` fails cleanly as FairPlay encryption, and `LC_BUILD_VERSION` / `LC_VERSION_MIN_MACOSX` above the §1.3 ceiling fails naming the version required).
- **Activation**: Like `WINDOWS-GAMES.md` §4.5, the kernel does **not** parse Mach-O. `imgact_binmisc` dispatches Mach-O magic (`0xFEEDFACF`, `0xCFFAEDFE`, `0xCAFEBABE`/`0xBEBAFECA`) to native launcher `darwinrun`, which enters `Abi::Darwin64` via `procctl`, maps the dynamic linker (`dyld`) as a Darwin mapping, and hands control to `dyld`.
- **Dyld Shared Cache (DSC) strategy**: Modern macOS apps link against `/usr/lib/libSystem.B.dylib` and `/System/Library/Frameworks/*.framework/*` assuming they exist in Apple's pre-linked shared cache. Our runtime bundle provides real `.dylib` / `.framework` binaries under `/compat/darwin` (and optionally a generated pre-linked cache later for startup speed).

### 5.2 Language Runtimes (The Foundation Every App Touches)
1. **C / POSIX (`libSystem.B.dylib` umbrella)**: re-exports `libsystem_kernel`, `libsystem_c`, `libsystem_pthread`, `libsystem_malloc`, `libsystem_platform`, `libdispatch`, `libdyld`, `libxpc`.
2. **Grand Central Dispatch (`libdispatch`)**: Apache-2.0 upstream! Runs directly over our `kevent_qos` + `workqueue` kernel primitives.
3. **Objective-C Runtime (`libobjc.A.dylib`)**: Must implement Apple's **64-bit non-fragile ABI** (`objc_msgSend` family in assembly, tagged pointers, ARC `objc_retain`/`objc_release`, `__objc_classlist`/`__objc_selrefs` sections, weak references, `@autoreleasepool`).
4. **Swift Runtime (`libswiftCore.dylib`, the standard library, and concurrency)**: Apache-2.0 with Runtime Library Exception. Applications expect the ABI-stable Swift 5 runtime in the OS: metadata sections (`__swift5_types`, `__swift5_proto`), witness tables, Swift calling conventions, and Objective-C interoperability. The Apple-framework overlays (the Swift interfaces to Foundation, AppKit, Dispatch, and others) are a separate piece of work: they are only as complete as the frameworks beneath them, and the ones Apple does not publish must be written.
5. **Bootstrap / `launchd` Daemon (`darwinlaunchd`)**: A minimal per-session native service holding the Mach bootstrap port registry (`bootstrap_look_up` / `bootstrap_register`) for service discovery (WindowServer, CoreAudio HAL, `notifyd`, XPC endpoints). Like `ntsessd` in `WINDOWS-GAMES.md`, it is **off the IPC hot path**—once two processes exchange port rights, `sys/mach` routes messages directly in the kernel. Otorongo already runs a session name service (`bootstrapd`) and designs pasteboard, notification, and Launch Services daemons over port-shaped IPC. Its proposed default, adopted here as the recommendation, is **one set of services per session**, with `darwinlaunchd` bridging Mach-O clients to them ([services design](file:///home/jkane/Projects/desktop/Otorongo/docs/design/SERVICES-IPC-BUNDLES.md)). Without Otorongo's session (another desktop), those services still have to be started for Darwin processes.
6. **C++ Runtime (`libc++`, `libc++abi`, `libunwind`, `compiler-rt`)**: from LLVM (Apache-2.0 with LLVM Exception), built to the Darwin ABI. Unwinding must handle Mach-O compact unwind information as well as DWARF, and C++ and Objective-C exceptions must cross each other's frames in Objective-C++.

### 5.3 What "Support" Means per Language

| Language | Run time | On-device build |
|---|---|---|
| **C** | `libSystem` | Clang |
| **C++** | `libc++`, `libc++abi`, `libunwind` | Clang |
| **Objective-C / Objective-C++** | `libobjc` (non-fragile ABI, ARC) | Clang, targeting the Apple runtime ABI |
| **Swift** | Swift runtime, standard library, overlays | `swiftc`, Swift Package Manager, C / Objective-C / C++ interoperability |

Other languages that compile to Mach-O may well work (G1 is about binaries), but they are not goals.

### 5.4 On-Device Cocoa Development

There are two ways to develop Cocoa software on the machine, and both are wanted:

| | **Native Otorongo** | **macOS target** (G8) |
|---|---|---|
| Output | FreeBSD ELF `.app`; no personality needed | Mach-O `.app` for macOS 14; runs under `Abi::Darwin64` and on a Mac |
| Languages | Swift (Cocoa API); no Objective-C interop | C, C++, Objective-C/C++, Swift |
| Cocoa surface | What Otorongo has built | What the runtime bundle implements |
| Availability | In progress now, on amd64 (see Otorongo's [roadmap](file:///home/jkane/Projects/desktop/Otorongo/docs/ROADMAP.md)) | From D2 (command line), D3 (windows), D7 (complete) |

They are linked by the **two-SDK test**: one Swift source builds against Apple's SDK on a Mac and against Otorongo natively. The documented differences are in action methods and selectors (`@IBAction`, `Selector("…")`, `@Responder`) and in the package dependency ([TWO-SDK.md](file:///home/jkane/Projects/desktop/Otorongo/samples/TWO-SDK.md)). The rest of this section is about the macOS target.

**Host model (recommended)**: run the compilers as **native AbyssBSD programs that cross-target `x86_64-apple-macos14` and `arm64-apple-macos14`**. They then do not depend on the personality being complete, and build speed does not pay for it. The products are Mach-O binaries that run under `Abi::Darwin64`. Running unmodified macOS-hosted toolchains is a compatibility test (D2), not what development depends on.

| Need | Plan | State |
|---|---|---|
| C-family compiler | Clang | Exists upstream |
| Swift compiler | `swiftc` with the Darwin targets, hosted on AbyssBSD | **Partly shown**: Otorongo's [spike C](file:///home/jkane/Projects/desktop/Otorongo/docs/spikes/C-objc-interop.md) built an AppKit slice for both Apple triples from a Linux host, with no Apple SDK (Swift 6.3.1, our own headers, swift.org's macOS standard library, a distribution `lld`). Static evidence only: nothing ran, and it used no Foundation. A FreeBSD host is still to be proven, and there is no FreeBSD `aarch64` Swift package yet |
| Linker and binary tools | LLVM `lld` (Mach-O), `llvm-lipo`, `llvm-ar`, `dsymutil` | Exists upstream; verify chained fixups and Swift/Objective-C metadata handling at D0 |
| **macOS SDK** (headers, module maps, Swift interfaces, `.tbd` link stubs) | Recommended: **our own SDK**, describing what the runtime bundle implements (§8, §10 Q9) | **Large new work**, growing with each framework |
| Build systems | `make`, CMake, Swift Package Manager; an `.app` bundling step | `.xcodeproj` / `xcodebuild` compatibility is open (§10 Q7) |
| Interface and resource compilers | Replacements for `ibtool` (XIB/storyboard → nib), `actool` (asset catalogs), and `momc` (Core Data models), plus the matching loaders in the frameworks | Apple's are closed; assume **new work** (survey at D0) |
| Metal shader compiler | The MSL pipeline of §6, used ahead of time | Follows D4/D5 |
| Signing | **Ad hoc signatures only** (no certificates or Apple account) | Needed for `arm64` output to also run on a real Mac |
| Debugger and profiler | LLDB over the Mach exception ports and thread-state calls (§4.4, §4.5) | Adds kernel debug requirements: `task_for_pid` policy, thread state, VM region queries |
| Testing | An XCTest-compatible framework | Evaluate `swift-corelibs-xctest`; Objective-C tests need more |
| Editor / IDE | Any native editor with `clangd` and SourceKit-LSP | Whether Xcode.app must run is open (§10 Q7) |

Programs built with this SDK for macOS 14 should be able to run on a real Mac for the same ISA. The conformance suite checks that: it is the strongest test that our SDK matches the real ABI.

---

## 6. Graphics & Metal-to-Vulkan (The Hardest Technical Mountain)

macOS games fall into **three** graphics paths, with vastly different engineering costs:

### Path A: Vulkan-Passthrough Shortcut (High-Value Early Win)
Many modern macOS game ports (e.g., Valve/Source 2 titles, Baldur's Gate 3, Godot/Vulkan, DXVK-macOS ports) use **Vulkan internally** and ship an embedded **`libMoltenVK.dylib`** to translate Vulkan → Metal at runtime.
- **Opportunity**: Our bundle can provide a **drop-in `libMoltenVK.dylib` / `libvulkan.1.dylib` override** (per-title manifest!) that bypasses Metal completely and thunks Vulkan calls straight to AbyssBSD's native Mesa Vulkan driver (`libvulkan.so` + Wayland `VK_KHR_wayland_surface`).
- **Payoff**: Native-speed Vulkan gaming for MoltenVK-backed macOS games *before* Metal translation is even finished.

### Path B: Legacy OpenGL 4.1 Core
Older macOS games and indie titles use `OpenGL.framework` (`CGL` / `NSOpenGLContext`).
- **Strategy**: Thin `OpenGL.framework` shim forwarding to Mesa's native OpenGL (via Zink/RADV/panvk) over Wayland/EGL, translating only `CGL` context creation and pixel formats.

### Path C: Native Metal 2 / Metal 3 → Vulkan (The Main Challenge)
Modern native macOS games (Unity, Unreal Engine 4/5, Resident Evil / Capcom RE Engine, Apple-native titles) speak **Metal** (`Metal.framework` + `MetalKit` + `CAMetalLayer`). Translating Metal → Vulkan requires solving **two** hard problems:

1. **API & Resource Translation (`Metal.framework` over Vulkan)**:
   - Objective-C objects (`MTLDevice`, `MTLCommandQueue`, `MTLCommandBuffer`, `MTLRenderCommandEncoder`, `MTLComputeCommandEncoder`, `MTLBuffer`, `MTLTexture`, `MTLHeap`, `MTLArgumentEncoder`) backed by Vulkan handles via `libdarwinrt.so`.
   - **Key semantic mismatches**:
     - *Unified memory (`MTLStorageModeShared`)* on Apple Silicon vs. discrete VRAM on AMD/Intel GPUs (requires host-visible BAR / staging management).
     - *Argument buffers & bindless resources* → Vulkan `VK_EXT_descriptor_indexing` / `VK_EXT_descriptor_buffer`.
     - *Render passes & tile memory* (`MTLLoadAction`/`MTLStoreAction`, tile shaders) → Vulkan dynamic rendering (`VK_KHR_dynamic_rendering`) and subpasses.
     - *Coordinate conventions*: Metal NDC Z is `[0, 1]` (matches Vulkan!), clip-space Y is flipped vs. Vulkan (handled via negative viewport height `VK_KHR_maintenance1`).
     - *Presentation*: `CAMetalLayer` nextDrawable → `IOSurface` / `dma-buf` swapchain presented to the session's Wayland compositor with explicit sync.

2. **Shader Translation (The Biggest Ecosystem Gap)**:
   Metal apps supply shaders in **two** forms:
   - **Precompiled `.metallib` (AIR — Apple Intermediate Representation)**: AIR is a customized LLVM bitcode format with Apple-specific intrinsics (`air.*`) and metadata. Requires an **AIR bitcode → SPIR-V** translator (clean-room Rust LLVM bitcode reader + AIR-to-SPIR-V lowering, or evaluating permissive open-source translators like `Iridium` at D0).
   - **Runtime MSL Source (`MTLDevice newLibraryWithSource:`)**: Many engines (and dynamically generated shaders) pass raw **Metal Shading Language** (a C++14 dialect with address spaces, templates, and Metal stdlib) at runtime. **No mature open-source MSL → SPIR-V compiler exists today** (Naga and Tint *emit* MSL, they do not *ingest* it). Solving this requires either:
     - (a) A Clang-based MSL frontend emitting LLVM IR/AIR → our AIR-to-SPIR-V backend (reusing Clang's C++14 parser), or
     - (b) A dedicated MSL-subset frontend in Rust for the shaders games actually emit.
   - *Shader caches* live in the title's writable layer, keyed by GPU driver + runtime bundle version.

---

## 7. Windowing, Audio, Input & AppKit Scope

### 7.1 The Two-Tier Framework Split

| Tier | Target Workloads | Required Frameworks | Complexity |
|---|---|---|---|
| **Tier 1: Game-Viable Cocoa** | SDL2/3, GLFW, Unity, Unreal, Godot, Feral/native Metal games | `Foundation` (basic), `CoreFoundation`, minimal `AppKit` (`NSApplication` runloop, single `NSWindow`/`NSView`, `NSEvent`, `NSScreen`, cursor lock/relative motion), `QuartzCore` (`CAMetalLayer`, `CVDisplayLink`), `CoreAudio` / `AudioToolbox`, `GameController` + `IOKit` HID, `Security` (minimal stubs) | **Large, but bounded** (hundreds of ObjC classes/selectors, not tens of thousands) |
| **Tier 2: Cocoa Applications** (a goal, after Tier 1) | Productivity apps, editors, and other Cocoa desktop software, including applications developed on device | Full `Foundation`, `Core Data`, full `AppKit` (Auto Layout, bindings, nib loading, `NSTableView`, menus, text system, documents, print, drag-and-drop, accessibility), `CoreGraphics` (Quartz 2D vector/PDF), `CoreText` (HarfBuzz/FreeType bridge), `CoreAnimation` (layer tree compositor), `CoreImage`, `AVFoundation` (without FairPlay); `SwiftUI` and `WebKit` deferred (§1.2) | **Massive** (multi-year effort; built from Otorongo's kits, §7.3, subject to §10 Q12) |

### 7.2 Mapping to AbyssBSD Native Services
- **Windowing (`AppKit` / `QuartzCore`)**: Each `NSWindow` maps to a Wayland `xdg_toplevel`, using `relative-pointer` and `pointer-constraints` for FPS mouse capture and `wp_presentation` / frame callbacks to drive `CVDisplayLink`. **Darwin processes depend on standard Wayland protocols only**, so they run under Otorongo's WindowServer, Scoria, or any other compositor. AppKit draws its own window frames. Otorongo's extensions (global menu bar, sheets, window layering) are probed at run time and degrade without failing ([Otorongo ADR-0004](file:///home/jkane/Projects/desktop/Otorongo/docs/adr/0004-standard-protocols-first.md)).
- **Audio (`CoreAudio` / `AudioToolbox` / `AVAudioEngine`)**: CoreAudio's HAL (`AudioUnit` / `AudioQueue` / `AudioObject*`) binds directly to AbyssBSD's `sound(4)` OSS device and later native shared-memory audio streams ([AUDIO.md](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/AUDIO.md) §6.4), matching CoreAudio's callback-driven low-latency model closely.
- **Input (`GameController` & `IOKit` HID)**: Backed by `sys/evdev` and `sys/hid` with `devd` hotplug—mapping Xbox/PlayStation/generic gamepads directly into `GCController` / `IOHIDManager`.
- **Coverage order**: Tier 2 grows from a declared list of reference applications (§10 Q10), built from source on device where source exists, so coverage is measured rather than assumed.
- **Packaging**: `.app` bundles run directly from their directory tree; `.dmg` disk images are unpacked or mounted read-only via a userspace tool (no in-kernel HFS+/APFS driver required in initial phases).

### 7.3 Otorongo: the Framework Source

[Otorongo](file:///home/jkane/Projects/desktop/Otorongo/README.md) is our alternative desktop for FreeBSD and AbyssBSD: a Mac OS X 10.2 (Jaguar) work-alike in Swift on Wayland, with a Cocoa-shaped SDK. It matters to this design in two ways.

1. **It is native software.** It is FreeBSD userland, so it needs no personality. It is one desktop under which Darwin applications run, along with Scoria and other compositors. [ADR-0026](adr/0026-desktop-scoria.md) still stands: Scoria is AbyssBSD's desktop (M-D). Otorongo is an alternative developed in its own tree, and this document does not schedule it in this repository's roadmap. Its lineage is the desktop that ADR-0026 replaced (ADR-0018).
2. **It is the planned source of the Cocoa frameworks.** Its kits are to be rebuilt as Mach-O with an Objective-C face inside the Darwin runtime bundle. Its [personality bridge](file:///home/jkane/Projects/desktop/Otorongo/docs/PERSONALITY-BRIDGE.md) is the other half of this section.

| Personality need | From Otorongo | Gap that stays here |
|---|---|---|
| AppKit (Tier 1 and 2) | `AppKit` kit | The macOS 14 surface beyond what Otorongo has needed |
| CoreGraphics | `CoreGraphics` kit (cairo backend) | A C interface for Mach-O callers |
| CoreText | Its text engine, with a `CoreText` face to come | The face itself |
| QuartzCore | Display link (planned) | `CAMetalLayer`, CoreAnimation |
| Services (§5.2) | `bootstrapd` and its service designs | The Mach bridge |
| Foundation, CoreFoundation, Core Data | **None.** Natively it uses the toolchain's Foundation, which is not bridged to Objective-C | All of it |
| `libobjc`, `dyld`, `libSystem`, Metal, GameController, CoreAudio | None | All of it (sharing CoreAudio is open) |

**State.** Do not read this as a finished AppKit. It began from Jaguar's classes and grows as its own applications need them; its phase documents are the authority on what exists. Its [API-shape decision](file:///home/jkane/Projects/desktop/Otorongo/docs/adr/0003-framework-api-shape.md) (amended 2026-11-29) sets no ceiling on API versions, only on visual style, which supersedes the class-list boundary still written in its framework design. Auto Layout, bindings, CoreAnimation, and TextKit 2 are not part of what it has built, and a [Cocoa compatibility review](file:///home/jkane/Projects/desktop/Otorongo/docs/reviews/2026-11-30-cocoa-compatibility.md) (2026-11-30, a point-in-time agent report) lists missing and differing members even in the core.

**How one source serves both.** Otorongo's decision (its "option A") is to recompile the Swift framework source for the Apple targets with Objective-C interoperability, keeping C-callable engines with Objective-C facades ("option B") as the fallback. Spike C showed the Swift classes exporting Apple's class names and selectors in Mach-O. Nothing ran. It established these dependencies:

- **Foundation blocks it.** Public `String` members are not exported without an Objective-C-bridged Foundation, and `swift-corelibs-foundation` is not one. §10 Q1 therefore gates Otorongo's Objective-C face as well as D2.
- **Runtimes.** Every Darwin app that loads these kits also loads the Swift and Swift concurrency runtimes, including apps written purely in Objective-C.
- **Source discipline.** Public classes, selectors, enums, and option sets follow the rules in Otorongo's API-shape decision.

> [!WARNING]
> **Subclassing is unproven and could limit option A for public classes.** Cocoa applications routinely subclass `NSView`, `NSWindowController`, `NSDocument`, and others. Swift maintainers have said that subclassing a Swift class from Objective-C is unsupported ([2017 forum thread](https://forums.swift.org/t/cannot-subclass-a-class-with-objc-subclassing-restricted-attribute/5674/)). The error in that thread is a compile-time attribute in Swift's generated header, which applications built against Apple's headers never saw, so it does not settle what happens to an existing binary. The open questions are at run time: do the framework's own Swift calls go through the Objective-C runtime and so reach an application's override, and does the subclass's object layout hold? This probably concerns Swift applications as much as Objective-C ones, since their binaries see AppKit as Objective-C classes. Spike C did not test it: its Objective-C caller only creates and calls the framework's classes, with hand-written interface declarations, and its one subclass is of `NSObject`. It is the first thing to test (§10 Q12). The result may be that option A works unchanged, that it works under added source rules (for example `@objc dynamic` on every overridable member), or that subclassable classes need real Objective-C implementations over Swift engines (option B), which is far more work for AppKit, where much behaviour lives in the classes.

**Appearance.** Otorongo draws everything in Jaguar's Aqua. Used unchanged, it would give macOS 14 applications Jaguar's appearance and control metrics. Applications with fixed layouts or custom drawing that assume modern metrics, dark mode, or visual-effect views may lay out or render wrongly, and Apple's fonts and symbol artwork cannot be shipped in any case. Whether the personality accepts the Aqua look, and which later metrics it must honour, is decided per compatibility need, measured on the reference applications (§10 Q10).

---

## 8. Licensing & Provenance Analysis (ADR-0007)

[ADR-0007](file:///home/jkane/Projects/OS/AbyssBSD-Rust/docs/adr/0007-license-and-clean-implementation.md) mandates BSD-2-Clause for AbyssBSD code and forbids consulting GPL sources. The macOS ecosystem introduces **APSL-2.0** and **Apache-2.0** into the policy picture:

| Component | Candidate Source | License | ADR-0007 Status |
|---|---|---|---|
| Kernel (`sys/mach`, `kernel/src/darwin/`, `lib/macho`, `lib/darwin-abi`) | AbyssBSD (Rust) | **BSD-2-Clause** | Clean |
| Native bridge (`libdarwinrt.so`, `darwinrun`, `darwinlaunchd`), Metal-to-Vulkan, CoreAudio, GameController | AbyssBSD (Rust) | **BSD-2-Clause** | Clean |
| `libdispatch`, `libswiftCore`, `swift-corelibs-foundation`, `swift-corelibs-xctest` | Apple / Swift upstream | **Apache-2.0** (with Runtime Exception) | Permissive; compatible for shipping in runtime bundles (confirm each at D0) |
| Clang, `lld`, LLDB, `libc++`, `libc++abi`, `libunwind`, `compiler-rt` | LLVM | **Apache-2.0 with LLVM Exception** | Permissive (confirm at D0) |
| Swift compiler, Swift Package Manager | Swift upstream | **Apache-2.0** (with Runtime Exception) | Permissive (confirm at D0) |
| Apple's macOS SDK (from Xcode) | Apple | **Proprietary** (Xcode and Apple SDKs Agreement) | **Recommended: do not ship or require it** (policy open, §10 Q9). The agreement appears to limit use to Apple-branded hardware (confirm the current official text at D0) |
| AbyssBSD macOS SDK | Written by us from public documentation, plus headers whose licences policy allows | **BSD-2-Clause**, other files keeping their own licences | Provenance rules needed before the first header (§10 Q9) |
| `dyld`, `objc4`, `CoreFoundation`, `libsystem` | Apple Open Source (Darwin) | **APSL-2.0** (weak file-level copyleft, FSF/OSI approved, *not* GPL) | **Policy decision required** (§10 Q1): ship unmodified in bundles vs. clean-room Rust/C reimplementation |
| Otorongo kits (AppKit, CoreGraphics, text, appearance) | Ours | **BSD-2-Clause** (Swift; its licence decision is still marked proposed) | Clean; its [dependency register](file:///home/jkane/Projects/desktop/Otorongo/LICENSES.md) must travel with the bundle: cairo (used under MPL-1.1), pixman, FreeType, HarfBuzz, fontconfig, Wayland libraries, bundled fonts |
| Cocotron (Cocoa/AppKit reference/subset) | Cocotron | **MIT** | Permissive |
| GNUstep (Foundation/AppKit) | GNUstep | **LGPL-2.1+** | Same unresolved LGPL policy as Wine/vkd3d-proton in `WINDOWS-GAMES.md` §13 Q1 |
| Darling (`darlinghq/darling`) | Darling | **GPL-3.0** | **Never consulted** (hard ADR-0007 boundary) |
| Indium / Iridium (Metal→Vulkan / AIR→SPIR-V) | Darling ecosystem | **Verify at D0** (likely GPL/MIT mix) | Do not consult until license is verified at source |

---

## 9. Crates, Verification & Phasing

### 9.1 Proposed Crates

| Crate / Module | Contents | Tested | `unsafe` |
|---|---|---|---|
| `lib/darwin-abi` | Generated XNU BSD + Mach trap tables (`x86_64`, `aarch64`), placements, `#[repr(C)]` XNU structs (`mach_msg_header`, `kevent64_s`, `commpage`, `stat64`), errno/signal maps | host (`cargo test`) | **forbidden** |
| `lib/macho` | 64-bit Mach-O & Universal/Fat parser, chained fixups, export trie, FairPlay and above-ceiling rejection | host, fuzzed | **forbidden** |
| `sys/mach` | Mach tasks, IPC port namespaces, port rights, port sets, `mach_msg`/`mach_msg2`, Mach semaphores | host (model tests), kernel | small (wait queues) |
| `kernel/src/darwin/` | `Abi::Darwin64`, dual-ABI dispatch, commpage, `ulock`→`umtx`, `kevent_qos`→`kqueue`, `workqueue`, `IOSurface`→`dma-buf`, Mach exceptions | kernel (`#[ktest]`), QEMU | minimal (uaccess/frames) |
| `arch/{x86_64,aarch64}` (extended) | XNU `svc #0x80` / `x16` / `TPIDRRO_EL0` / `GSBASE` / 16 KiB `aarch64` emulation hooks | QEMU (`x86_64` + `aarch64`) | yes (arch boundary) |
| Darwin Runtime (new top-level tree) | `darwinrun`, `darwinlaunchd`, `libdarwinrt.so`, `dyld`/loader, `libSystem`, `libobjc`, C++ and Swift runtimes, `Metal`→Vulkan + AIR/MSL compiler, `Foundation`, `AppKit` and `CoreGraphics` (built from Otorongo's source, §7.3), `CoreAudio`, `GameController`, unavailable-service frameworks (§1.2) | conformance suite | thunks / `objc_msgSend` asm |
| Darwin Developer SDK (new top-level tree) | SDK headers, module maps, Swift interfaces, `.tbd` stubs, toolchain packaging, interface and resource compilers, ad hoc signing | conformance suite, including runs on a real Mac | none expected in our Rust tools |

### 9.2 Prerequisites

| Needs | From | For |
|---|---|---|
| `Abi` personality seam, VFS `altroot` | `LINUXULATOR.md` L1 | D1 |
| Mapping-origin dual-ABI dispatch, case-insensitive `namei`, `imgact_binmisc`, bundle/jail machinery | `WINDOWS-GAMES.md` W1–W5 | D1 / D5 |
| Vulkan in QEMU (Venus), `dma-buf`, explicit sync, RADV/panvk | `GRAPHICS.md` M-G.3 / M-G.5 / M-G.6 | D3 / D4 |
| `sound(4)` + native audio streams | `AUDIO.md` A2–A4 | D4 |
| Self-hosted native development: Clang/LLVM running on AbyssBSD | `ROADMAP.md` Phase 11 (its self-hosting item names Rust) | D2 |
| A Swift compiler hosted on AbyssBSD that targets macOS | Otorongo uses FreeBSD's `swift6` package natively (amd64), and its spike C targeted Apple from Linux. **The combination, and any `aarch64` FreeBSD Swift, are not yet shown** (a risk to every both-ISA exit that builds Swift) | D2 / D7 |
| Otorongo's Objective-C face for AppKit and CoreGraphics (its Phase 8, which expects this design's D2/D3 underway) | Otorongo [roadmap](file:///home/jkane/Projects/desktop/Otorongo/docs/ROADMAP.md) | D3 |
| The rest of Otorongo's Cocoa surface: its Phase 5 (tables, text, documents, panels) and keyed nib loading (scheduled there when an application needs it) | Otorongo roadmap | D6 / D7 |

### 9.3 Proposed Phasing (D0–D7)

| Stage | Work | Exit Criterion |
|---|---|---|
| **D0** | **Surveys, Spikes & Policy**: corpus import/selector/framework scanner over real macOS games & apps; license audit (APSL-2.0, Apache-2.0, LLVM Exception, LGPL, Apple SDK terms, Indium/Iridium); AIR vs. runtime-MSL prevalence survey; spike building C, C++, Objective-C, and Swift for macOS 14 from AbyssBSD or FreeBSD without Apple's SDK, extending Otorongo's spike C (Swift, Linux host, static only); the subclassing experiment (§10 Q12); interface/resource compiler survey; choose reference applications; write ADR, including the languages allowed in the runtime bundle (G6) | ADR accepted with §10 Q1, Q2, and Q7–Q12 settled (Q3 and Q4 already are) |
| **D1** | **Kernel Seam & Static/Minimal Mach-O**: `Abi::Darwin64`, `lib/darwin-abi`, `lib/macho`, `sys/mach` ports & `mach_msg2`, commpage, `ulock`, version identity (§1.3), `darwinrun`, minimal `libSystem` | Unmodified macOS `x86_64` and `aarch64` CLI "hello" + Mach IPC / `ulock` / `kqueue` conformance suite pass in QEMU (compared against ground truth recorded on macOS 14) |
| **D2** | **Dynamic Linker, Language Runtimes & CLI Toolchain**: `dyld` (chained fixups, `@rpath`), `libdispatch` + `workqueue`, `libobjc` (64-bit non-fragile ABI), C++ runtime, Swift runtime, `darwinlaunchd`; first SDK slice, native cross-targeting Clang / `swiftc` / `lld`, ad hoc signing, command-line LLDB | Unmodified macOS CLI tools (Swift, ObjC, Rust, C++, Homebrew binaries) run under `/compat/darwin` on both ISAs; C, C++, Objective-C, and Swift programs, including a mixed-language one, are **built on device**, run, and can be debugged there |
| **D3** | **Tier-1 Windowing + Vulkan Passthrough**: minimal `AppKit` (`NSWindow`/`NSEvent` over Wayland), `CoreAudio` over `sound(4)`, `GameController`/`IOKit` HID over `evdev`, `libMoltenVK` passthrough shim, OpenGL 4.1 shim; matching SDK slice | Unmodified SDL2/Vulkan (MoltenVK-backed) and OpenGL macOS test apps render with sound and input in QEMU (Venus) and on hardware; a programmatic (no XIB) AppKit window app in Objective-C and in Swift is built and run on device |
| **D4** | **Metal → Vulkan & AIR Shader Translation**: `Metal.framework` + `CAMetalLayer`/`IOSurface` over Vulkan/`dma-buf`; AIR (`.metallib`) → SPIR-V translator | Stock macOS Metal sample apps and first precompiled-shader Metal indie games reach scripted frames on RADV / panvk |
| **D5** | **Runtime MSL Compilation & Packaging**: MSL source (`newLibraryWithSource:`) → SPIR-V pipeline; immutable bundles, `.app` manifests, `prison.rs` jails, launch integration for each desktop (Otorongo's Launch Services; `scoria-launch` under Scoria) | First commercial/engine Metal games (Unity/Unreal/Godot) run reliably with rollbackable bundles |
| **D6** | **Cocoa Applications**: incremental `CoreGraphics`, `CoreText`, `CoreAnimation`, full `Foundation`, `Core Data`, broader `AppKit`; excluded-API behavior (§1.2) | The chosen reference Cocoa applications run, including ones built for earlier releases; applications that link excluded frameworks launch |
| **D7** | **Cocoa Development on Device**: XIB/storyboard, asset catalog, and model compilers; XCTest-compatible testing; app bundling; debugger and language server integration; whatever §10 Q7 decides about Xcode projects | On a clean AbyssBSD install, an Objective-C and a Swift Cocoa application, each with interface files and assets, are built, tested, debugged, and run; the same builds run on a Mac with macOS 14 |

---

## 10. Open Questions (To Settle Before Any ADR)

1. **APSL-2.0 & Upstream Darwin Policy**: May immutable runtime bundles ship unmodified Apple open-source libraries under APSL-2.0 (`dyld`, `objc4`, `CoreFoundation`, `libsystem_c`)—similar to how `WINDOWS-GAMES.md` considers shipping third-party Win32/DXVK libraries—or must the entire Darwin runtime be clean-room BSD-2-Clause / Apache-2.0? Shipping APSL-2.0 `objc4`/`dyld` cuts years off D2, while pure clean-room keeps provenance uniform.
2. **Runtime MSL (`newLibraryWithSource:`) Strategy**: How prevalent is runtime MSL compilation vs. precompiled `.metallib` (AIR) across the target macOS game corpus? If most target games compile MSL at runtime, embedding a Clang/LLVM MSL frontend in the bundle is far more realistic than writing a C++14 MSL parser in Rust from scratch.
3. **Target macOS Version Identity** (settled 2026-11-30): the newest release Apple has stopped servicing, today macOS 14 (§1.3).
4. **Tier-2 General GUI Apps** (settled 2026-11-30): Cocoa applications and developing them on device are goals, after games (G4, G8). SwiftUI is separate (Q8).
5. **macOS Ground-Truth Test Oracle**: `WINDOWS-GAMES.md` can run Windows in a bhyve VM on the build server. Apple's macOS licence restricts virtualization to Apple hardware, so recording ground truth (and the D7 run-on-a-Mac check) needs a Mac running macOS 14 in the developer/CI loop, for each ISA we compare. A Mac Pro (2013) is in hand, but Apple's last release for it is macOS 12 (confirm). The [two-SDK test](file:///home/jkane/Projects/desktop/Otorongo/samples/TWO-SDK.md) is a second, source-level oracle. Its Mac half has been partly run; record which macOS version that Mac runs.
6. **16 KiB `aarch64` Edge Cases**: Verify whether any macOS `arm64` games rely on 16 KiB hardware fault granularity (e.g., guard pages or `mprotect` write-barriers in JITs/GCs) that would behave subtly differently if emulated over 4 KiB pages without enforcing 16 KiB protection grouping in `sys/vm`.
7. **Xcode.app and Xcode Projects**: Does "development on device" require running **Xcode.app** itself, or the toolchain of §5.4 with any editor? This document assumes the latter. Xcode.app is a very large AppKit application that leans on private frameworks and is licensed for Apple-branded hardware. Separately: must `.xcodeproj` projects build (an `xcodebuild` replacement), or are Swift Package Manager, CMake, and `make` enough at first?
8. **SwiftUI**: Swift the language is a goal; SwiftUI the framework is not yet. macOS 14 applications use it increasingly, and it is closed-source, so it would be written from nothing. Is it a goal after D7, or a non-goal?
9. **SDK Choice and Provenance**: This document recommends an AbyssBSD-written SDK. The alternative is that the user supplies a copy of Apple's SDK, which is far less work, but Apple's licence appears not to permit using it on non-Apple hardware (§8), and on-device development would then depend on a Mac or an Apple download. If we write our own, what may it be written from? Settle which sources are allowed (public documentation, APSL-2.0 and Apache-2.0 headers, MIT projects), whether symbol and selector lists observed from application binaries or a Mac may be used, and how each file's origin is recorded. This depends on Q1. Otorongo's [ADR-0002](file:///home/jkane/Projects/desktop/Otorongo/docs/adr/0002-licence.md) (public documentation, the published shape of the API, MIT sources) is a working precedent for what may be consulted.
10. **Reference Applications**: Which games (D3–D5) and Cocoa applications (D6–D7) define done? They should be redistributable or obtainable without the Mac App Store, and the Cocoa set should include some with source.
11. **How Mach-O Frameworks Reach Native Libraries**: Otorongo's kits draw through cairo and shape text with HarfBuzz, FreeType, and fontconfig, and AppKit talks to Wayland through `libwayland`. Rebuilt as Mach-O (§7.3), do they call the native ELF libraries through `libdarwinrt.so` thunks, as Vulkan does in §4.1, or are those libraries also built as Mach-O? Thunks reuse the system's copies but need every call, callback, and allocator crossing to be correct. Mach-O builds fit bundle immutability (G5) but duplicate the stack.
12. **Can Applications Subclass the Frameworks?** (§7.3): settle by experiment before relying on Otorongo's option A for the public classes. It needs a real Objective-C runtime, which the personality will not have before D2, so run it **on a Mac** at D0 (the same channel as the two-SDK test): an Objective-C subclass and a Swift subclass, both built as against an Objective-C framework, of a class in a Swift-built framework. Check that the framework's own calls reach each override and that added instance variables survive. Try it with overridable members as they are and marked `@objc dynamic`, each with and without library evolution (which Otorongo's kits use). The personality's own runtime must repeat it at D2. If no variant passes, which classes move to Objective-C facades, and what does that change in Otorongo's API-shape decision?
