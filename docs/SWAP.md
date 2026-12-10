# Swap and memory pressure (P11.3): audit and plan

Status: audit written 2026-12-01, before any code. Reference: `sys/vm/vm_pageout.c`,
`vm_pagequeue.h`, `swap_pager.c`, `vm_swapout.c`, `vm_fault.c` (`vm_waitpfault`), `vm_meter.c`,
and `sys/kern/subr_vmem`-free paths (`vm_wait`, `vm_page_alloc` flags). Plan: [PHASE11.md](PHASE11.md) P11.3.

## 1. What FreeBSD does

- **Queues.** Each domain keeps active, inactive and laundry queues (plus unswappable and wired).
  A page enters inactive when the active scan finds it unreferenced (`pmap_ts_referenced`), and
  the inactive scan frees clean unreferenced pages, moves dirty ones to laundry, and promotes
  referenced ones. The daemon runs one inactive pass towards `v_free_target`, and a second thread
  (the laundry thread) writes the dirty queue out, paced by a shortfall and a background rate.
- **Reverse mapping.** Every mapped page has `pv` entries; `pmap_remove_all`/`pmap_ts_referenced`
  find and clear every mapping of a page without knowing its address spaces. That is what lets the
  daemon take one page of a shared object away from every process at once.
- **Swap pager.** An object of type default or swap holds its swapped pages in a radix tree of
  `swblk` (32 slots each); a `vm_page`'s dirty data is written by `swp_pager_putpages` in clusters,
  and `vm_fault` reads it back with the page-in cluster. Swap space is a blist per device;
  `swapon` adds a device and `swapoff` pages everything back in. Reservations
  (`swap_reserve`, `vm.overcommit`, `RLIMIT_SWAP`) are separate from allocation.
- **Waiting.** `vm_page_alloc` failing makes `vm_wait` sleep for the daemon; `M_WAITOK` sleeps.
  `vm_fault` waits (`vm_waitpfault`) and retries; it does not fail. When free memory and swap
  are both gone, the daemon's OOM pass (`vm_pageout_oom`) kills the largest process.

## 2. What AbyssBSD has

| Piece | Here | Gap |
|---|---|---|
| Thresholds, allocation classes, wakeup | `sys/vm/src/pageout.rs`, as FreeBSD's formulas | none |
| Page daemon | `kernel/src/mm/pageout.rs`: frees clean pages of pager (file) objects that nothing maps, oldest objects first, via `reclaim_clean` | Takes no anonymous page, no mapped page, no dirty page; no queues, no ageing |
| Laundry | none; the syncer and writers write files back (`vfs::pagecache`, `Object::sync`) | Dirty file pages that must be written to free memory wait for the syncer's cadence |
| Reverse mapping | **none.** A page table maps pfns of the objects that the space's entries reach; nothing records which spaces map an object, or a page. `Object` has a `backing` pointer and no list of its shadows | The central gap: the daemon cannot take a mapped page away |
| Reference bits | not read | `pmap_ts_referenced` has no counterpart; hal exposes no accessed-bit operation |
| Swap pager | none. `md` and `tmpfs` hold their data in kernel memory (compat-deviations: "no swap") | all of it |
| Waiting for memory | none: the allocating thread reclaims clean file pages itself and fails (`ENOMEM`, `SIGBUS` with `BUS_OOMERR`, heap panic) when nothing is left | `vm_fault` fails where FreeBSD waits; the heap panics where `M_WAITOK` sleeps |
| OOM | none | |
| sysctls | `vm.swap_info`, `vm.swap_reserved` exist as empty or constant values (`kernel/src/vmmeter.rs`) | |
| `RLIMIT_SWAP`, `swapon(2)`, `swapoff(2)`, `swapctl` | not enforced / absent | |

A measured case: the P11.1 build never ran out of memory in a 16 GiB guest. In a 4 GiB guest the
same build is expected to end in `SIGBUS` or an allocation failure, since its working set is
mostly anonymous pages of `rustc` and the linker, which the daemon cannot take.

## 3. The design decisions

1. **Reverse mapping, at object level.** FreeBSD's per-page `pv` lists cost memory and ours has no
   such structure to extend. Pages here belong to exactly one object, and a space maps a page only
   through a map entry whose object chain reaches that object. So each object records the spaces
   that hold it in an entry directly (a counted `Weak` list, maintained where entries gain or lose
   an object: `map`, `fork`, shadowing, `unmap`, `collapse`), and each backing object records the
   shadows over it (FreeBSD's `shadow_head`). Taking a page away walks the object and the shadows
   that do not hold their own copy of that index, and for each space removes the page-table
   entries in the entry's range (with a TLB shootdown by `loaded_cpus`). This needs the spaces' map
   locks with `try_lock`, as the reclaimers already must not wait for a lock.
2. **Referenced bits.** x86's accessed bit and arm64's access flag (`AF`, with hardware update
   where FEAT_HAFDBS exists, else a fault) must be readable and clearable per mapping. hal gets
   `test_and_clear_referenced`. Without it the daemon cannot tell hot from cold: it would take
   the oldest page, which is wrong for a build's compiler.
3. **Queues.** An active and an inactive queue per domain of page descriptors (an index into the
   object's page map plus the object), a laundry queue behind them; the first scan moves
   unreferenced active pages to inactive, the inactive scan frees clean ones and queues dirty
   ones. Size is the object's page count, so the queue entries are a few words per page: watch
   memory use (the P11.1 request audit applies: no allocation that grows with memory under a
   lock).
4. **Swap pager as a `Pager`.** Anonymous objects become swap-backed on their first pageout, as
   FreeBSD's default pager converts to swap. It implements the existing `Pager` trait (`fill`,
   `write_back`, `write_back_run`), so the object code that fills a page on fault, and the dirty
   tracking already there, are reused. Swap blocks live in a per-object radix map of slot
   numbers; the device side is a bitmap allocator over the `freebsd-swap` partitions, written
   through the storage layer's `strategy`.
5. **Faults wait.** `FaultError::OutOfMemory` today ends in `SIGBUS`. With a laundry the fault
   waits for the daemon (a wait queue woken as pages free), retrying, and the signal is for
   "nothing can be freed and no swap" only, which is the OOM kill's case.
6. **Dump partitions.** A dump partition is also of type `freebsd-swap` (DUMP.md, ADR-0030;
   designed, not built). `swapon` of a device the dump has claimed must refuse; and the machines'
   disk rule holds: swap only on a partition of AbyssBSD's own disk, chosen by serial number. Who
   builds the dump code is not recorded in the tree: **ask before adding the device interface.**

## 4. Order

1. hal: referenced-bit operations (x86_64, aarch64) with host-checkable page-table tests.
2. Object-level reverse mapping, and the daemon taking clean mapped file pages with it (the
   first behaviour change: no `SIGBUS` for want of clean unmapped pages). Tests in `sys/vm`.
3. Queues and ageing; the laundry thread writing dirty file pages (replaces waiting for the
   syncer under pressure).
4. Swap space and the swap pager; anonymous pages swapped out and read back; pattern test.
5. `swapon`/`swapoff`/`swapctl`, `vm.swap_info`, `swapinfo(8)`, `RLIMIT_SWAP`, reservations.
6. Fault and heap waits; the OOM kill (`vm_pageout_oom` as written).
7. `tmpfs` and `md` swap-backed.
8. Exit: P11.1's build in a guest too small for it in RAM (if stock completes it); kyua
   `sbin/swapon`, `sys/vm`; `fsck_ffs` clean.

Each step ends with its tests and a guest run. Steps 1 and 2 change no interface a user can see.

## 5. Progress

- **Step 1 (2026-12-01): referenced bit.** `pt::PageTable::age` reads and clears it for a range of
  mappings; both formats (x86 accessed bit, Arm access flag) and the SMMU's implement it.
  Not yet used. Arm's flag is cleared by software only if the hardware updates it (`TCR_EL1.HA`,
  not enabled) or the access-flag fault sets it again: step 3 enables whichever the CPU has.
- **Step 2 (2026-12-01): the daemon takes mapped clean file pages.** There is no `pv` list;
  `vm::object::take_mapped_clean` takes pages out of file objects that an entry or shadow holds
  (never a written page, a page of an object a transfer is using, or one a writable shared
  mapping maps), and `AddressSpace::revoke_all` finds the mappings by walking every space's
  entries down their object chains (a global weak list of spaces) and clears them, flushing
  before the frames are freed. A fault that finds no page now waits for the daemon, holding no
  lock (`vm_waitpfault`), and fails only after three passes that free nothing. Taking the page
  out of its object before the mappings go means a fault cannot map it again in between.
  Not honoured yet: `mlock` of a file mapping (wiring is accounting until step 4 makes it fault
  pages in). Measured in a 864 MiB guest: a 2 GiB sparse file read twice through a shared mapping
  (`tests/user/maprd.c FILE 2048 2 sparse`) ended in `SIGBUS` at once before (`v_dfree` 1,000);
  it passes now in 2.4 s, every page right (`v_dfree` 853,244). Finding for step 3: *writing*
  that file (no `sparse`) failed with `ENOMEM` on both kernels, since dirty pages are not
  written back to make room: the laundry is what fixes it.
- **Step 3, first part (2026-12-02): a file bigger than memory can be written and read.**
  Two causes, both found in the guest: (1) `reclaim_clean` took an object to be mapped when
  more than its owners held an `Arc` of it, so a writer's own clone made its file unfreeable;
  now map entries and shadows hold it through `object::Held`, which counts mappers
  (`Object::is_mapped`). (2) A write holds the file's transfer guard for the call, and
  asynchronous write-backs hold it until they finish, so no one could free the file's pages
  meanwhile and the writer got `ENOMEM`. Now a writer short of memory frees the clean pages behind
  it (`drop_clean_behind`), does so early when the page daemon is wanted, and otherwise waits for
  the daemon (`vfs::pagecache::set_memory_waiter`). A first version that only waited ended in
  a heap panic (a 136 KiB request in soft updates) because the file cache had taken the
  pages the kernel's structures need: freeing before the end is what prevents it. In an 864 MiB
  guest, `dd` of 4 GiB now takes 7.4 s (before: `ENOMEM` at 788 MiB), `fsck_ffs` clean.
  Still to do in step 3: the queues and ageing, and the laundry for dirty pages.
- **Step 3, second part (2026-12-02): ageing, laundry, and the daemon's waits.**
  The daemon looks at mapped clean file pages in two looks, as the active and inactive queues give:
  pages it aged on an earlier pass (`Page::aged`: their mappings' referenced bits were cleared)
  that no one has used since are taken and freed; pages used since stay; pages not yet aged have
  their bits cleared now (x86 only: on Arm the access flag has no hardware update enabled, so
  nothing is cleared and the second look takes them as unused). There are no queue lists: an
  object's pages are the queue, a cursor per object and the global object list give the order.
  The laundry is `vm::object::launder`: when a pass falls short it starts write-back of files' dirty
  pages, to be freed on the next. A heap allocation that finds no block waits for the daemon
  (`pageout::wait_for_heap`) where the thread may sleep, except the daemon itself. Measured in an
  863 MiB guest: a 2 GiB sparse file read three times through a mapping 5.7 s (a first version that
  paused 100 ms between the ageing pass and the freeing pass: 27 s; one that did not pause at all
  hung the guest, the daemon starving the program of the map's lock), 4 GiB three times 9.3 s,
  `dd` of 4 GiB 2.2 s. Open: wired pages and `mlock` of files are not honoured here (step 4).
- **Step 4 (2026-12-02): anonymous pages go to swap and come back.** `kernel/src/swap.rs` holds
  the devices (a disk or partition `swapon(2)` names, claimed against mounting; a bitmap per
  device; slots numbered across devices), and the daemon swaps out what a process maps and its
  shadows hold (`Object::process_anonymous`; the kernel's own anonymous objects, tmpfs, shared
  memory and graphics buffers are not listed: the kernel reaches those through pointers or
  hands them to devices; a first version that listed them crashed on the shared page). A page
  goes through the same two looks as a file page's: aged on one pass, and on a later pass, if
  its mappings' referenced bits are still clear, marked on its way out, unmapped everywhere
  (flush), written to a slot, and freed. A lookup that finds a page swapped out, or on its way,
  is a fill: it reads the slot into a new page (`Object::swap_in`) or waits for the write to end.
  `vm.swap_info`, `vm.swap_total` and `vm.nswapdev` are real. Bugs found on the way, in the
  guest: free paths gave back swap slots with a list that grew with the object (a panic at
  exit with memory short); and **`resident_page` and `code_page` skipped a shadow's swapped copy
  and handed out the page below it**, so a prefault mapped the file's original page over a
  process's relocated data (processes executing small addresses, killed with `SIGSEGV`):
  both now stop at a swapped copy (`a_swapped_copy_hides_the_page_below`). `resolve` now waits
  for the daemon for every caller (a program loader writing a new stack, a debugger), not only
  faults. Measured in an 863 MiB guest with a 4 GiB swap disk (`--extra-disk`): 1,400 MiB of
  anonymous memory written and read back twice, all pages right, in 2 min 18 s (1 min 33 s in
  the kernel: each page is its own I/O). Written in runs of up to 32 pages to slots in a row
  (`SwapSpace::alloc_run`), it takes 19.6 s (12 s in the kernel). Wired pages (`mlock`) are
  taken as in use by the aging look, but a page wired after it is not held.
- **Step 5 (2026-12-02): `swapon`, `swapoff`, `vm.swap_info`.** `swapoff(2)` marks the device
  closing (nothing new goes on it), reads every page back that has a slot on it
  (`vm::object::swap_in_range`), and removes it; `ENOMEM` if they cannot all be read back,
  `EBUSY` if a write was still under way. With 623 MB swapped, `swapoff` emptied the device and
  `swapon` took it again. `swapinfo(8)` reads the real device size and use. **Not done:**
  `RLIMIT_SWAP` and `vm.overcommit` (`swap_reserve`): per-user accounting of every private writable
  mapping, which `compat-deviations.md` keeps as "kept, not enforced".
- **Step 6 (2026-12-02): out of memory.** A pass that frees and ages nothing, with no swap
  slot free and free pages under `v_free_severe`, four passes running, kills the process with the
  most resident pages (not init; `vm_pageout_oom`), with `SIGKILL` and a console line in
  FreeBSD's words. A process waiting for memory in a fault ends its wait when it has been
  killed. Without swap, 1,500 MiB of anonymous memory in an 863 MiB guest is killed after 6 s,
  and the machine goes on (before: `SIGBUS` or a hang). Faults and the program loader wait
  for the daemon for 20 passes, as long as it may take to decide that; heap allocations wait
  where the thread may sleep. Not done: protecting a process from the kill (`procctl`
  `PROC_SPROTECT`), and counting what a process has on swap.
- **Step 7 (2026-12-02): `tmpfs` swap-backed.** Its files' objects join the swappable ones; file reads
  and `ftruncate` read a swapped page back (`page_here_or_swapped`) instead of taking it for a
  hole. A 1.3 GB file in a `tmpfs` in an 863 MiB guest, with a swap disk: written, read back with
  the same hash, 460 MB of swap used while it was there, none after `rm`. **Not done:** `md(4)`
  swap disks (`mdconfig -t swap`) stay in kernel memory; POSIX and System V shared memory are not
  swapped (they stay opt-in until each is checked for kernel pointers into its pages).
- **The exit test (2026-12-02), not met yet.** Stock FreeBSD 15.1 builds the tree (`build --arch
  all`, the unit tier, `check`) in a 2 GiB guest with a 4 GiB swap disk, all three passing in 8 min
  40 s and using 14 MB of swap, so it is the page cache and the daemon's work, not swap, that
  the tree needs there. The same run on AbyssBSD has found, one at a time (each fixed): the daemon
  allocating a 128 KiB write buffer with no memory (now made once at start); the swap write
  copying a block of its own (one page at a time when free memory is under `v_free_min`); the
  heap retrying forever when free pages were many but scattered (only a pass that frees pages
  counts as progress now); and a page-table lock held through a whole address space's scan
  (taken per page). It also showed that **heap blocks of pages in a row fail once pages for objects
  have been freed at random** (a 64 KiB request with 566 MB free): memory is now split in two
  zones, as domains of the buddy allocator: an eighth of RAM (at least 32 MiB) for the
  kernel's blocks, where object pages do not go, and the rest for object pages. What was open then
  is the next entry.
- **The exit test, found and fixed one at a time (2026-12-02).** What the 2 GiB runs showed, in the
  order they were found; each is fixed on `p11` unless it says open:
  1. **File data lost by a big write (the `unknown file type` object files).** `pagecache::write_fresh`
     marks the pages of a write dirty a run at a time, at the end of the call; short of memory,
     `make_room` freed the file's clean pages behind the writer, and the pages the same write had
     just filled were clean to the object, so a 432-page `write(2)` of rustc's was dropped whole and
     read back as old disk contents. The run is flushed (marked dirty) first now (`Written::flush`).
  2. **A killed process kept waiting for memory forever** (the outer loop of `AddressSpace::fault`
     did not look at `killed_pending`; `resolve`'s did), so the OOM kill freed nothing.
  3. **Writers gave up with `ENOMEM` too early**: three passes of the daemon that freed nothing
     (it spends passes aging pages); now `WAITS` = 20 as for a fault, a pass that starts write-back
     (`LAUNDERED`) counts as progress, and a wait with no progress pauses 50 ms
     (`WRITE_PAUSE_NS`) so twenty of them take as long as a disk transfer.
  4. **The UFS paths that make a new block's pages** (`carry_moved`, `apply_new_space`) took
     `ENOMEM` at the first failure, holding the inode; they use `pagecache::room` (the writer's wait).
  5. **Writers hold back under `v_free_min`** (`pagecache::set_memory_tight`, `pageout::tight`):
     before, they took the last pages, and `exec` then failed with `ENOMEM` (a bare 608 pages free).
  6. **Infallible heap allocations of a block of pages in a row panicked** when the kernel zone was
     scattered: the disk's write copy (`Disk::write_parts`, 128 KiB: now `send_copy`, in halves),
     the read run's buffer (`FilePager::fill_run`: reads in pieces of 64 KiB, `READ_PIECE`), and
     `Object::page_or_fill`'s cluster buffer (halves down to one page: `fill_one`). **Open:** more
     of these exist (`start_read_parts`' `vec![0; n]` in `storage/src/disk.rs`, `finish_reads`'
     assembly, UFS cells); audit with `grep -rn 'vec!\[0' sys kernel` and give each a fallible
     path or a smaller size.
  7. **No-swap runs are not a test of swap.** `rustc`'s link step alone holds ~1.5 GiB there, so the
     OOM kill is right; always `swapon /dev/vtbd1` first (the scripts do).
  Tools made on the way: the NMI report (`kernel/src/panic.rs`) now also lists every thread's
  wait message and channel and the page daemon's stage, passes, free count (`pageout::debug_state`:
  `bhyvectl --vm=NAME --cpu=N --inject-nmi`, every CPU idle in the dump means a lost wakeup, not a
  spin). The result is in §6.1.
- **Page-in clustering and swap copies (2026-12-03).** The P11 suite found sequential swap-in at
  75.9 µs a page against FreeBSD's 3.5: one page read per fault. Two things FreeBSD does were
  missing. (1) A fault on a swapped page now reads its neighbors too, where their slots follow
  one another, in one transfer into fresh pages (`swap_pager_getpages`), as far as `vm_fault`
  reads ahead: 16 aligned pages for a fault out of order, and 7 ahead growing to 255 for faults
  in order. The window is kept per object (FreeBSD: per map entry). (2) A page read back keeps
  its slot until it may be written (`PGA_SWAP_SPACE`; `vm_pager_page_unswapped`): the fault
  maps it without write rights, so the first write faults and gives the slot back, as does
  anything in the kernel that asks for the page; unwritten, it leaves memory again without a
  write. Slots so held are given back when swap is full, and by `swapoff`. Not done: the pages
  read ahead are not put on an inactive queue (there is none), and only the few around the
  fault are mapped with it (FreeBSD maps the cluster, `vm_fault_prefault`). Found by the review
  on the way: taking aged pages looked for them from where the aging had just moved past
  them, walking the whole object for every batch of 256, so that the page daemon spent about
  12 µs on each page it evicted; each look has its own place now (anonymous and mapped file
  pages). `vm.stats.vm.v_swapin`, `v_swappgsin`, `v_swapout` and `v_swappgsout` count. In a
  2 GiB guest with 4 GiB of anonymous memory and 8 GiB of swap, reading it all back a second
  time: 24.8 µs a page and every page written out again before, 3.1 µs and 23 pages written
  after; a random read 273 µs before, 47 µs after. Found by review too: a shadow folding into the object below could let that object's page hide the
  shadow's own newer one out on swap.

## 6. Second audit: what waits, and what is allocated, under write load (2026-12-02)

The 2 GiB runs kept turning up one failure after another (SWAP.md §5), so this compares the
whole path with FreeBSD's instead of mending the next symptom. FreeBSD references: `kern_malloc.c`,
`vm_kern.c`, `vm_page.c`, `vfs_bio.c`, `vm_pageout.c`. Read against `kernel/src/mm`, `sys/vfs/src/pagecache.rs`,
`sys/vm/src/object.rs`, `sys/storage/src/disk.rs`.

| | FreeBSD | AbyssBSD now | Verdict |
|---|---|---|---|
| A thread that finds no page | `vm_wait_doms` sleeps with **no timeout and no give-up** on `vm_min_domains`, until the free count is above the minimum again; `M_WAITOK` and `VM_ALLOC_WAITOK` never fail. The only exit is the out-of-memory kill (`vm_pageout_oom`) | Each caller has its own bounded loop (20 passes, 3 passes, none at all): `ENOMEM` and a panic are the way out. Found: `pread` (`fill` out of memory returned at once: now `fill_waiting`), the UFS new-block pages, `exec`, the partial-page branch of `write_fresh` (a retry that succeeded still failed: `failed` kept the first error) | **Wrong.** One wait, as FreeBSD's: sleep on the free count, no counter; the OOM kill is the exit. Replace the per-caller counters |
| Throttling a writer | `bwillwrite` sleeps while `buf_dirty_count_severe` (dirty buffers over `hidirtybuffers`), woken by `buf_daemon`; no give-up | Sync at the end of a call over a dirty limit; a hold-back under `v_free_min` (`tight`) | Same idea, weaker: should sleep on the dirty count, woken by write completion |
| Large allocations | `malloc` zones to 64 KiB (`KMEM_ZMAX`), larger through `kmem_malloc`: single pages mapped into kernel virtual memory (`vm_kern.c` `kmem_malloc_domain`), **no physically contiguous block** | Every allocation over 4096 bytes is one buddy block of pages in a row; failure panics (`handle_alloc_error`) | **Different, and the cause of the panics** (48 KiB to 508 KiB requests failing with free memory). Fix: a `kmem` arena (see below) |
| I/O data | Done on the pages themselves (`vm_page`s in a `buf`, `vfs_bio` maps them) | Mostly lent (`start_sync`, `fill_fresh`), but `Disk::write_parts`, `start_read_parts`, `finish_reads`, and the cluster fallback of `page_or_fill` copy into a heap `Vec` of the run's size | Use the lent paths; shrink the run when a buffer is not to be had (the fallback asks for a *bigger* buffer than the pages it could not get) |
| Reclaim | Inactive queue, laundry thread, page clustering; the daemon scans by queue order | Per-object scans (clean pages), then mapped pages by two looks, laundry by object | Fine for now; see the aging notes (§5) |

What this says to build, in order:
1. One wait for memory (`vm_wait`'s): every sleepable allocation of a page waits on one queue until free memory is
   above the first mark; no idle counters. Callers that hold locks the daemon needs keep a bounded wait (as
   `M_NOWAIT` callers do), and report failure, never panic.
2. The data-sized heap buffers of the I/O paths go, or become fallible.
3. A `kmem` arena for heap blocks above the largest class, only if (1) and (2) leave the zone report
   (`zone user/kernel: ... blocks by order` in a panic or NMI dump) showing free pages with no blocks of the order wanted.
   Before it: trace how an `IoBuf::Owned(Vec<u8>)` pointer becomes a device address (virtio-blk, nvme) — a heap
   that is not in the direct map breaks any driver that does arithmetic on it — and make `dealloc` of a mapped
   block deferred (no shootdown with interrupts off, no `Vec` push while the kernel map is locked).

### 6.1 What was built from it, and the result (2026-12-02)

- **`kmem`** (`kernel/src/mm/kmem.rs`, `PageSource::alloc_mapped`): a heap request over 8 KiB is single
  pages mapped one after another in kernel virtual memory, as FreeBSD's `kmem_malloc` does. A free only links the
  block (through its own first bytes) and wakes the `kmem` thread, which unmaps it and does the shootdown:
  frees come with interrupts off or a lock held. `vm::dma::set_mapped_alias` lets a device's mapping of a
  `Vec<u8>` or `Box<[u8]>` find each page's direct-map address (one range per page). Blocks of 8 KiB and
  less are still buddy blocks. The panic and NMI dumps print both zones and `HeapStats` (including
  `mapped_pages` and `large_by_order`).
- Also found by the dumps: **a page left marked `paging`** (`anon_used` only tried the lock) made every lookup of
  it yield forever, all CPUs spinning in `page_or_fill`; synchronous run writes were outside the running-bytes
  limit (now counted and throttled in `write_back_run`); `exec`'s head read and the disk layer's buffers needed
  pages in a row.
- **Result:** with swap on, in a 2 GiB guest: `build --arch all` 3 min 16 s, the unit tier 3 min 48 s (286 groups),
  `check` 2 min 13 s, no panic, no `ENOMEM`; stock 15.1 8 min 40 s for the three. Not run yet on this tree: the boot
  tier, aarch64 (built and clippy-clean only), and the kyua `sys/vm` and `sbin/swapon` cases.
- **Still to do:** the unit test `anonymous_pages_swap_out_and_come_back` fails about one run in five
  (parallel tests share the global swap registries); the data-sized copies in `Disk::write_parts` and `start_read_parts` could use lent pages
  (FreeBSD does I/O on the pages); one wait primitive for every sleepable page allocation (the table in §6,
  row 1, is still the plan: per-caller counters remain).
- **Reservations (2026-12-10).** `vm.overcommit`, `vm.swap_reserved` and per-user `RLIMIT_SWAP`:
  `VmMap` charges each private writable (by maximum rights) entry to the mapping thread's real user
  through `vm::map::Account`, at `insert`, `insert_stack`, stack growth and `fork` (reserved before
  anything changes, so a refusal leaves the parent as it was); `Entry::release` gives it back at unmap and
  exit. FreeBSD 15.1 keeps `ui_vmsize` in pages and compares it with the limit in bytes-as-given, so
  the limit here is in pages too (stock check in `tests/user/overcommit.c`); `mmap` refused for lack of
  reservation is `EINVAL`, `fork` is `ENOMEM`. Open: partial unmaps, and shared memory, are not charged as FreeBSD's
  object charges are.
- **Out-of-memory ranking (2026-12-10).** `oom_kill` adds the pages a process has on swap (`vmspace_swap_count`: each
  entry's object chain, windowed by the entry) to its resident pages, under the map's `try_lock`. Unit test:
  `swapped_pages_are_counted_through_the_chain`.
- **The other per-user limits (2026-12-10).** `kernel/src/uidinfo.rs` keeps `ui_sbsize`, `ui_pipecnt`, `ui_umtxcnt` and
  `ui_vmsize` per real user; socket buffers charge through `sync::meter::Meter` (the `inet` and `socket` crates
  stay free of the kernel), pipes charge at `pipe()`, and `UMTX_SHM_CREAT` holds a `UmtxCharge` as long as the
  registration lasts. Socket creation can now fail with `ENOBUFS` (`Socket::try_new_in`, `Socket::try_new`).
- **Charging rule, probed on FreeBSD 15.1 (2026-12-10).** Anonymous memory is charged by its maximum rights unless
  it is `PROT_NONE`; a private file mapping only once it is writable (`mmap` or `mprotect`, `ENOMEM` if refused);
  shared file mappings never. A POSIX shared-memory object is charged by its size (`ftruncate`, given back on shrink
  or close) and a System V segment at `shmget` until `IPC_RMID` and the last detach (`tests/user/swapres.c`).
- **Shared memory swaps (2026-12-10).** POSIX shared-memory objects and System V segments are
  `Object::file_anonymous`, so the daemon lists them. Found by a 1200 MiB `pwrite`/`pread` test in a 629 MiB
  guest: `pagecache::read` took a swapped page's read-back for failure when memory was short (it waits now,
  `here_waiting`); the daemon skips an object a writer is inside, so a write that found no memory could never be
  helped (`Shm::write` lets the object go and waits for the daemon between tries); and a slow disk made a pass last
  seconds, so waiters now count each swap run as progress. Not checked on aarch64 or under a jail; `SHM_LARGEPAGE`
  still does not exist.
- **Out of swap kills sooner (2026-12-10).** In an 800 MiB guest with a 700 MiB swap disk, `swaptest 1600 1 anon`
  panicked the kernel (an allocation with no page, the kernel's reserve gone) before any kill: with swap full, each
  pass freed a few pages but aged 16,000 that had nowhere to go, which the stuck count took for work. A pass that
  frees under an eighth of what it needs, short of memory with no swap room, now counts, and two of them kill
  (`OOM_PASSES` 2). The same run now ends with `out of swap space; killed (265492 pages)` (resident plus swapped
  pages: the ranking), swap given back, no panic.
