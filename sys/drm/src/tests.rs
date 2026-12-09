// SPDX-License-Identifier: BSD-2-Clause
//! The DRM core on the host: a mock driver, heap pages, a user-memory
//! arena, and a devfs that records its nodes.

#![allow(unsafe_code, reason = "Sleepable::assume on a host thread")]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::collections::HashMap;
use std::sync::Mutex;

use abi::drm::*;
use abi::errno::Errno;
use addr::PAGE_SIZE;
use sched::Sleepable;
use vfs::CharDevice;

use crate::gem::OFFSET_START;
use crate::{DriverInfo, DrmDriver, DumbLimits, Env, UserMemory};

fn s() -> Sleepable {
    // SAFETY: a host test thread may sleep.
    unsafe { Sleepable::assume() }
}

#[derive(Default)]
struct HeapPages {
    pages: Mutex<HashMap<u64, Box<[u8; 4096]>>>,
    next: core::sync::atomic::AtomicU64,
}

impl HeapPages {
    fn insert(&self, page: Box<[u8; 4096]>) -> vm::Pfn {
        let n = self
            .next
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            + 1;
        self.pages.lock().unwrap().insert(n, page);
        vm::Pfn(n)
    }
}

// SAFETY: no `page_ptr` of its own: the default lends no address.
unsafe impl vm::object::PageOps for HeapPages {
    fn unmap(&self, _s: &sched::Sleepable, _cut: &[vm::object::Evicted]) {}

    fn alloc_zeroed(&self) -> Option<vm::Pfn> {
        Some(self.insert(Box::new([0; 4096])))
    }
    fn alloc_copy(&self, from: vm::Pfn) -> Option<vm::Pfn> {
        let c = Box::new(*self.pages.lock().unwrap()[&from.0]);
        Some(self.insert(c))
    }
    fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<vm::Pfn> {
        let mut p = Box::new([0; 4096]);
        fill(&mut p[..]);
        Some(self.insert(p))
    }
    fn free(&self, pfn: vm::Pfn) {
        assert!(
            self.pages.lock().unwrap().remove(&pfn.0).is_some(),
            "double free"
        );
    }
    fn uncache(&self, _pfn: vm::Pfn) {
        UNCACHED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    fn access(&self, pfn: vm::Pfn, f: &mut dyn FnMut(vm::object::PageBytes<'_>)) {
        f(vm::object::PageBytes::over(
            &mut self
                .pages
                .lock()
                .unwrap()
                .get_mut(&pfn.0)
                .expect("freed page")[..],
        ));
    }
}

// Who the test says is calling: a process number, and whether it is the
// superuser.
std::thread_local! {
    static CALLER: std::cell::Cell<(i32, bool)> = const { std::cell::Cell::new((1, true)) };
}

/// How many times a page was taken out of the caches.
static UNCACHED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// "User memory": addresses are offsets into one arena, from `BASE`.
struct Arena(Mutex<Vec<u8>>);
const BASE: u64 = 0x1000;

impl UserMemory for Arena {
    fn copy_in(&self, dst: &mut [u8], src: u64) -> Result<(), Errno> {
        let m = self.0.lock().unwrap();
        let at = usize::try_from(src.checked_sub(BASE).ok_or(Errno::EFAULT)?).unwrap();
        dst.copy_from_slice(m.get(at..at + dst.len()).ok_or(Errno::EFAULT)?);
        Ok(())
    }
    fn copy_out(&self, dst: u64, src: &[u8]) -> Result<(), Errno> {
        let mut m = self.0.lock().unwrap();
        let at = usize::try_from(dst.checked_sub(BASE).ok_or(Errno::EFAULT)?).unwrap();
        m.get_mut(at..at + src.len())
            .ok_or(Errno::EFAULT)?
            .copy_from_slice(src);
        Ok(())
    }
}

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
static NODES: Mutex<Vec<(String, u16, u32)>> = Mutex::new(Vec::new());

struct TestDevfs;

impl vfs::devices::Registry for TestDevfs {
    fn make(
        &self,
        path: &[u8],
        mode: u16,
        _: u32,
        gid: u32,
        _: Arc<dyn CharDevice>,
    ) -> Option<u64> {
        let p = String::from_utf8(path.to_vec()).unwrap();
        let mut n = NODES.lock().unwrap();
        if n.iter().any(|(q, ..)| *q == p) {
            return None;
        }
        n.push((p, mode, gid));
        Some(1)
    }
    fn alias(&self, path: &[u8], target: &[u8]) -> bool {
        let p = String::from_utf8(path.to_vec()).unwrap();
        let t = String::from_utf8(target.to_vec()).unwrap();
        let t = String::from(t.trim_start_matches("../"));
        let mut n = NODES.lock().unwrap();
        let Some((_, mode, gid)) = n.iter().find(|(q, ..)| *q == t).cloned() else {
            return false;
        };
        n.push((p, mode, gid));
        true
    }
    fn destroy(&self, _: &Sleepable, path: &[u8]) {
        let p = String::from_utf8(path.to_vec()).unwrap();
        NODES.lock().unwrap().retain(|(q, ..)| *q != p);
    }
}

/// One test at a time has the mock kernel: its user memory (at fixed
/// addresses), descriptor tables and timers, and the crate's list of cards
/// (which a panic walks) are shared. Held until the test's thread ends.
fn take_turn() {
    static TURN: Mutex<()> = Mutex::new(());
    std::thread_local! {
        static HELD: std::cell::OnceCell<std::sync::MutexGuard<'static, ()>> =
            const { std::cell::OnceCell::new() };
    }
    HELD.with(|held| {
        held.get_or_init(|| {
            // A test that failed holding it does not fail the rest.
            TURN.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
    });
}

fn setup() {
    take_turn();
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let arena: &'static Arena = Box::leak(Box::new(Arena(Mutex::new(std::vec![0; 1 << 16]))));
        let pages: &'static HeapPages = Box::leak(Box::default());
        crate::init(Env {
            user: arena,
            caller: || {
                let (pid, superuser) = CALLER.get();
                crate::Caller { pid, superuser }
            },
            pages,
            log: |a| LOG.lock().unwrap().push(std::format!("{a}")),
            now_ns: || 5_000_000_000,
            ticker: || Box::new(TestTicker(Mutex::new(None))),
            export_dmabuf: |_, buf, cloexec, rdwr| {
                let mut t = DESCRIPTORS.lock().unwrap();
                t.push((buf, cloexec, rdwr));
                Ok(100 + i32::try_from(t.len()).unwrap())
            },
            export_syncfile: |_, file, _| {
                let mut t = SYNC_FILES.lock().unwrap();
                t.push(file);
                Ok(200 + i32::try_from(t.len()).unwrap())
            },
            import_syncfile: |_, fd| {
                let t = SYNC_FILES.lock().unwrap();
                let i = usize::try_from(fd - 201).map_err(|_| Errno::EBADF)?;
                t.get(i).cloned().ok_or(Errno::EBADF)
            },
            export_syncobj: |_, obj, _| {
                let mut t = SYNC_OBJS.lock().unwrap();
                t.push(obj);
                Ok(300 + i32::try_from(t.len()).unwrap())
            },
            import_syncobj: |_, fd| {
                let t = SYNC_OBJS.lock().unwrap();
                let i = usize::try_from(fd - 301).map_err(|_| Errno::EBADF)?;
                t.get(i).cloned().ok_or(Errno::EBADF)
            },
            import_eventfd: |_, fd| {
                let t = EVENTFDS.lock().unwrap();
                let i = usize::try_from(fd - 401).map_err(|_| Errno::EBADF)?;
                t.get(i).cloned().ok_or(Errno::EBADF)
            },
            import_dmabuf: |_, fd| {
                let t = DESCRIPTORS.lock().unwrap();
                let i = usize::try_from(fd - 101).map_err(|_| Errno::EBADF)?;
                t.get(i).map(|(b, ..)| b.clone()).ok_or(Errno::EBADF)
            },
        });
        vfs::devices::set_registry(Box::leak(Box::new(TestDevfs)));
        USER.set(arena).ok();
    });
}

static USER: std::sync::OnceLock<&'static Arena> = std::sync::OnceLock::new();

/// The descriptors the mock kernel has handed out for dma-bufs, from 101.
static DESCRIPTORS: Mutex<Vec<(Arc<crate::DmaBuf>, bool, bool)>> = Mutex::new(Vec::new());

/// The synchronisation objects the mock kernel has handed out descriptors
/// for, from 301.
static SYNC_OBJS: Mutex<Vec<Arc<crate::SyncObj>>> = Mutex::new(Vec::new());

/// The eventfds the mock kernel has, from 401.
static EVENTFDS: Mutex<Vec<Arc<dyn crate::Signal>>> = Mutex::new(Vec::new());

/// The descriptors the mock kernel has handed out for sync files, from 201.
static SYNC_FILES: Mutex<Vec<Arc<crate::SyncFile>>> = Mutex::new(Vec::new());

type Timer = (usize, fn(&Sleepable, usize));
static TIMERS: Mutex<Vec<Timer>> = Mutex::new(Vec::new());

/// A timer that waits to be fired by hand ([`fire`]) or by [`pump`].
struct TestTicker(Mutex<Option<usize>>);

impl crate::Ticker for TestTicker {
    fn arm(&self, _delay_ns: u64, f: fn(&Sleepable, usize), arg: usize) {
        *self.0.lock().unwrap() = Some(arg);
        let mut t = TIMERS.lock().unwrap();
        t.retain(|(a, _)| *a != arg);
        t.push((arg, f));
    }
    fn cancel(&self) {
        if let Some(arg) = self.0.lock().unwrap().take() {
            TIMERS.lock().unwrap().retain(|(a, _)| *a != arg);
        }
    }
}

/// Fires the frame timers of card `unit`, as the softclock would.
fn fire(unit: u32) {
    let due: Vec<Timer> = {
        let mut t = TIMERS.lock().unwrap();
        let (due, keep) = t.drain(..).partition(|(a, _)| *a >> 8 == unit as usize);
        *t = keep;
        due
    };
    for (arg, f) in due {
        f(&s(), arg);
    }
}

/// A blocking commit waits for its frame: here it gets one.
pub(crate) fn idle(unit: u32) {
    fire(unit);
}

struct Mock {
    dumb: Option<DumbLimits>,
    kms: Option<crate::kms::Kms>,
    placement: crate::gem::Placement,
    /// The byte ranges the core asked to clean, by buffer size.
    cleaned: Arc<Mutex<Vec<u64>>>,
}

impl DrmDriver for Mock {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "mock",
            desc: "A mock",
            date: "20261122",
            major: 1,
            minor: 2,
            patch: 3,
        }
    }
    fn kms(&self) -> Option<&crate::kms::Kms> {
        self.kms.as_ref()
    }
    fn dumb(&self) -> Option<DumbLimits> {
        self.dumb
    }
    fn dumb_placement(&self) -> crate::gem::Placement {
        self.placement
    }
    fn sync_for_device(&self, _: &crate::gem::Gem, range: core::ops::Range<u64>) {
        self.cleaned.lock().unwrap().push(range.end - range.start);
    }
    fn cap(&self, cap: u64) -> Option<u64> {
        (cap == 0x1000).then_some(7)
    }
}

fn card(dumb: bool, kms: bool) -> Arc<crate::Card> {
    setup();
    crate::register(Arc::new(Mock {
        dumb: dumb.then(DumbLimits::default),
        kms: kms.then(|| mock_display(&Calls::default())),
        placement: crate::gem::Placement::SYSTEM_COHERENT,
        cleaned: Arc::default(),
    }))
    .unwrap()
}

/// A card with a display whose hardware calls are recorded.
fn card_logged() -> (Arc<crate::Card>, Calls) {
    setup();
    let calls = Calls::default();
    let c = crate::register(Arc::new(Mock {
        dumb: Some(DumbLimits::default()),
        kms: Some(mock_display(&calls)),
        placement: crate::gem::Placement::SYSTEM_COHERENT,
        cleaned: Arc::default(),
    }))
    .unwrap();
    (c, calls)
}

/// Opens the card through its node, as devfs does.
fn open(c: &Arc<crate::Card>) -> Arc<crate::Open> {
    c.open_file().unwrap()
}

/// [`open`] by a process that is not the superuser's.
fn open_by_user(c: &Arc<crate::Card>) -> Arc<crate::Open> {
    CALLER.set((2, false));
    let f = open(c);
    CALLER.set((1, true));
    f
}

fn call(f: &Arc<crate::Open>, req: u32, arg: &mut [u8]) -> Result<usize, Errno> {
    f.ioctl_file(&s(), req, arg, 3)
}

fn w(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn get_cap_arg(cap: u64, value: u64) -> Vec<u8> {
    w(&[&cap.to_ne_bytes(), &value.to_ne_bytes()])
}

fn create_dumb_arg(height: u32, width: u32, bpp: u32) -> Vec<u8> {
    w(&[
        &height.to_ne_bytes(),
        &width.to_ne_bytes(),
        &bpp.to_ne_bytes(),
        &[0u8; 20],
    ])
}

fn handle_arg(handle: u32, len: usize) -> Vec<u8> {
    let mut v = handle.to_ne_bytes().to_vec();
    v.resize(len, 0);
    v
}

fn u32_of(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

fn read_u64(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}

#[test]
fn registers_a_card_node_and_frees_the_unit() {
    let c = card(false, false);
    // The device is drm/<unit>; dri/card<unit> is the name clients open.
    let names = [
        std::format!("drm/{}", c.unit()),
        std::format!("dri/card{}", c.unit()),
    ];
    for name in &names {
        let n = NODES.lock().unwrap();
        let (_, mode, gid) = n.iter().find(|(p, ..)| p == name).unwrap();
        assert_eq!((*mode, *gid), (0o660, 44));
    }
    c.unregister(&s());
    assert!(
        NODES
            .lock()
            .unwrap()
            .iter()
            .all(|(p, ..)| !names.contains(p))
    );
}

#[test]
fn the_first_open_is_master_and_masters_hand_over() {
    let c = card(false, false);
    let a = open(&c);
    let b = open(&c);
    assert_eq!(call(&b, DRM_IOCTL_SET_MASTER, &mut []), Err(Errno::EBUSY));
    assert_eq!(call(&b, DRM_IOCTL_DROP_MASTER, &mut []), Err(Errno::EINVAL));
    assert_eq!(call(&a, DRM_IOCTL_DROP_MASTER, &mut []), Ok(0));
    assert_eq!(call(&b, DRM_IOCTL_SET_MASTER, &mut []), Ok(0));
    drop(b);
    // Closing the master leaves none; the next to ask gets it.
    assert_eq!(call(&a, DRM_IOCTL_SET_MASTER, &mut []), Ok(0));
    c.unregister(&s());
}

#[test]
fn mastership_is_the_superusers_or_the_one_process_that_had_it() {
    let c = card(false, false);
    CALLER.set((7, false));
    // The first to open is master, whoever it is, and keeps that say.
    let a = open(&c);
    let b = open(&c);
    assert_eq!(call(&a, DRM_IOCTL_DROP_MASTER, &mut []), Ok(0));
    assert_eq!(call(&a, DRM_IOCTL_SET_MASTER, &mut []), Ok(0));
    assert_eq!(call(&b, DRM_IOCTL_SET_MASTER, &mut []), Err(Errno::EACCES));
    // Another process with the same file has no say.
    CALLER.set((8, false));
    assert_eq!(call(&a, DRM_IOCTL_DROP_MASTER, &mut []), Err(Errno::EACCES));
    CALLER.set((8, true));
    assert_eq!(call(&a, DRM_IOCTL_DROP_MASTER, &mut []), Ok(0));
    CALLER.set((1, true));
    c.unregister(&s());
}

#[test]
fn a_new_master_does_not_vouch_for_the_old_ones_clients() {
    let c = card(false, false);
    let first = open(&c);
    let client = open(&c);
    let mut magic = [0u8; 4];
    call(&client, DRM_IOCTL_GET_MAGIC, &mut magic).unwrap();
    call(&first, DRM_IOCTL_DROP_MASTER, &mut []).unwrap();
    let second = open(&c);
    assert_eq!(
        call(&second, DRM_IOCTL_AUTH_MAGIC, &mut magic),
        Err(Errno::EINVAL)
    );
    call(&second, DRM_IOCTL_DROP_MASTER, &mut []).unwrap();
    call(&first, DRM_IOCTL_SET_MASTER, &mut []).unwrap();
    assert_eq!(call(&first, DRM_IOCTL_AUTH_MAGIC, &mut magic), Ok(0));
    assert!(client.is_authenticated());
    c.unregister(&s());
}

#[test]
fn caps() {
    let c = card(true, true);
    let f = open(&c);
    let get = |cap: u64| {
        let mut a = get_cap_arg(cap, 99);
        call(&f, DRM_IOCTL_GET_CAP, &mut a).map(|_| read_u64(&a, 8))
    };
    assert_eq!(get(DRM_CAP_DUMB_BUFFER), Ok(1));
    assert_eq!(get(DRM_CAP_DUMB_PREFERRED_DEPTH), Ok(24));
    assert_eq!(get(DRM_CAP_TIMESTAMP_MONOTONIC), Ok(1));
    assert_eq!(get(DRM_CAP_CURSOR_WIDTH), Ok(64));
    assert_eq!(get(DRM_CAP_ADDFB2_MODIFIERS), Ok(1));
    assert_eq!(get(DRM_CAP_SYNCOBJ), Ok(1));
    assert_eq!(get(0x1000), Ok(7));
    assert_eq!(get(0x7777), Err(Errno::EINVAL));
    c.unregister(&s());
}

#[test]
fn client_caps_need_kms_and_atomic_turns_on_planes() {
    let nokms = card(false, false);
    let f = open(&nokms);
    let mut a = get_cap_arg(DRM_CLIENT_CAP_ATOMIC, 1);
    assert_eq!(
        call(&f, DRM_IOCTL_SET_CLIENT_CAP, &mut a),
        Err(Errno::EOPNOTSUPP)
    );
    nokms.unregister(&s());

    let c = card(false, true);
    let f = open(&c);
    let set = |cap, value| {
        let mut a = get_cap_arg(cap, value);
        call(&f, DRM_IOCTL_SET_CLIENT_CAP, &mut a)
    };
    assert_eq!(
        set(DRM_CLIENT_CAP_WRITEBACK_CONNECTORS, 1),
        Err(Errno::EINVAL)
    );
    assert_eq!(set(DRM_CLIENT_CAP_ATOMIC, 3), Err(Errno::EINVAL));
    assert_eq!(set(DRM_CLIENT_CAP_ATOMIC, 2), Ok(0));
    assert_eq!(set(DRM_CLIENT_CAP_ATOMIC, 1), Ok(0));
    assert_eq!(set(DRM_CLIENT_CAP_WRITEBACK_CONNECTORS, 1), Ok(0));
    assert_eq!(set(DRM_CLIENT_CAP_ATOMIC, 0), Ok(0));
    assert_eq!(set(0x99, 1), Err(Errno::EINVAL));
    c.unregister(&s());
}

#[test]
fn version_copies_names_to_the_caller() {
    let c = card(false, false);
    let f = open(&c);
    let user = USER.get().unwrap();
    let (name_at, desc_at) = (BASE + 0x100, BASE + 0x200);
    // name: room for 16; date: no buffer; desc: room for 3, so cut.
    let mut a = w(&[
        &[0u8; 12],
        &[0u8; 4],
        &16u64.to_ne_bytes(),
        &name_at.to_ne_bytes(),
        &0u64.to_ne_bytes(),
        &0u64.to_ne_bytes(),
        &3u64.to_ne_bytes(),
        &desc_at.to_ne_bytes(),
    ]);
    assert_eq!(call(&f, DRM_IOCTL_VERSION, &mut a), Ok(0));
    assert_eq!((u32_of(&a, 0), u32_of(&a, 4), u32_of(&a, 8)), (1, 2, 3));
    assert_eq!(read_u64(&a, 16), 4); // name_len
    // The caller gave no buffer for the date; its length is reported.
    assert_eq!(read_u64(&a, 32), 8);
    let mut name = [0u8; 4];
    user.copy_in(&mut name, name_at).unwrap();
    assert_eq!(&name, b"mock");
    let mut desc = [0u8; 3];
    user.copy_in(&mut desc, desc_at).unwrap();
    assert_eq!(&desc, b"A m");
    assert_eq!(read_u64(&a, 48), 6); // desc_len
    c.unregister(&s());
}

#[test]
fn dumb_buffers_have_handles_offsets_and_mappings() {
    let c = card(true, true);
    let f = open(&c);
    let mut a = create_dumb_arg(600, 799, 32);
    assert_eq!(call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut a), Ok(0));
    let handle = u32_of(&a, 16);
    let pitch = u32_of(&a, 20);
    let size = read_u64(&a, 24);
    assert_eq!(handle, 1);
    // 799 * 4 = 3196, to a multiple of 64.
    assert_eq!(pitch, 3200);
    assert_eq!(size, (3200u64 * 600).next_multiple_of(PAGE_SIZE));

    let mut m = handle_arg(handle, 16);
    assert_eq!(call(&f, DRM_IOCTL_MODE_MAP_DUMB, &mut m), Ok(0));
    let off = read_u64(&m, 8);
    assert!(off >= OFFSET_START * PAGE_SIZE);
    let page = off / PAGE_SIZE;
    assert!(f.mmap(page, size / PAGE_SIZE).is_ok());
    assert_eq!(
        f.mmap(page, size / PAGE_SIZE + 1).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(f.mmap(page - 1, 1).err(), Some(Errno::EINVAL));
    assert_eq!(f.mmap(0, 1).err(), Some(Errno::EINVAL));

    // The kernel can fill it through the handle.
    let gem = f.gem(handle).unwrap();
    gem.with_page(1, &mut |p| p.write(&[0xab])).unwrap();
    gem.with_page(1, &mut |p| assert_eq!(first(p, 1), [0xab]))
        .unwrap();
    assert_eq!(gem.with_page(gem.pages(), &mut |_| {}), Err(Errno::EINVAL));

    // A second buffer gets the next handle and a later offset.
    let mut a2 = create_dumb_arg(64, 64, 32);
    assert_eq!(call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut a2), Ok(0));
    assert_eq!(u32_of(&a2, 16), 2);

    let mut d = handle_arg(handle, 4);
    assert_eq!(call(&f, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d), Ok(0));
    assert_eq!(
        call(&f, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d),
        Err(Errno::EINVAL)
    );
    assert_eq!(f.mmap(page, 1).err(), Some(Errno::EINVAL));
    // Handle 1 is free again; offsets are not reused.
    let mut a3 = create_dumb_arg(64, 64, 32);
    assert_eq!(call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut a3), Ok(0));
    assert_eq!(u32_of(&a3, 16), 1);
    c.unregister(&s());
}

#[test]
fn dumb_validation() {
    let c = card(true, false);
    let f = open(&c);
    let mk = |w, h, bpp| {
        let mut a = create_dumb_arg(h, w, bpp);
        call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut a)
    };
    assert_eq!(mk(0, 10, 32), Err(Errno::EINVAL));
    assert_eq!(mk(10, 0, 32), Err(Errno::EINVAL));
    assert_eq!(mk(10, 10, 0), Err(Errno::EINVAL));
    // A very wide buffer is fine; the limit is on the bytes.
    assert_eq!(mk(1 << 18, 1, 32), Ok(0));
    // 16384 x 16384 x 8 bytes is over the limit of 1 GiB.
    assert_eq!(mk(16384, 16384, 64), Err(Errno::EINVAL));
    assert_eq!(mk(16, 16, 8), Ok(0));
    c.unregister(&s());

    let nodumb = card(false, false);
    let g = open(&nodumb);
    let mut a = create_dumb_arg(1, 1, 32);
    assert_eq!(
        call(&g, DRM_IOCTL_MODE_CREATE_DUMB, &mut a),
        Err(Errno::ENOTTY)
    );
    nodumb.unregister(&s());
}

#[test]
fn arguments_are_resized_to_the_structure() {
    let c = card(false, false);
    let f = open(&c);
    // A caller built against an older, shorter `drm_get_cap` (8 bytes:
    // only the capability) is zero-extended; the reply is cut to what it
    // passed.
    let req8 = (DRM_IOCTL_GET_CAP & !(0x1fff << 16)) | (8 << 16);
    let mut a = (DRM_CAP_TIMESTAMP_MONOTONIC).to_ne_bytes().to_vec();
    assert_eq!(call(&f, req8, &mut a), Ok(0));
    assert_eq!(a.len(), 8);
    // A longer one is accepted, its tail left alone.
    let req24 = (DRM_IOCTL_GET_CAP & !(0x1fff << 16)) | (24 << 16);
    let mut b = get_cap_arg(DRM_CAP_TIMESTAMP_MONOTONIC, 0);
    b.extend_from_slice(&[0xee; 8]);
    assert_eq!(call(&f, req24, &mut b), Ok(0));
    assert_eq!(read_u64(&b, 8), 1);
    assert_eq!(&b[16..], &[0xee; 8]);
    c.unregister(&s());
}

#[test]
fn unknown_requests_are_logged_and_refused() {
    let c = card(false, false);
    let f = open(&c);
    LOG.lock().unwrap().clear();
    // _IOWR(d, 0xA4, ...) is the gamma table: not in this slice.
    assert_eq!(
        call(&f, DRM_IOCTL_MODE_GETGAMMA, &mut [0; 32]),
        Err(Errno::ENOTTY)
    );
    assert!(
        LOG.lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("0xa4") && l.contains("not implemented"))
    );
    // Not a DRM request at all.
    assert_eq!(
        call(&f, abi::ioctl::FIONREAD, &mut [0; 4]),
        Err(Errno::ENOTTY)
    );
    // A driver's own range goes to the driver, which has none.
    let own = (DRM_IOCTL_GET_CAP & !0xff) | 0x40;
    assert_eq!(call(&f, own, &mut [0; 16]), Err(Errno::ENOTTY));
    c.unregister(&s());
}

#[test]
fn events_are_read_whole_and_poll() {
    use abi::event::{POLLIN, POLLRDNORM};
    let c = card(false, true);
    let f = open(&c);
    assert_eq!(f.poll(POLLIN | POLLRDNORM, None), 0);
    let mut buf = [0u8; 64];
    assert_eq!(
        f.read(&s(), &mut vfs::ReadBuf::new(&mut buf), 0, true),
        Err(Errno::EAGAIN)
    );

    let ev = |seq| {
        DrmEventVblank {
            base: DrmEvent {
                kind: DRM_EVENT_FLIP_COMPLETE,
                length: 32,
            },
            user_data: 9,
            tv_sec: 1,
            tv_usec: 2,
            sequence: seq,
            crtc_id: 3,
        }
        .to_bytes()
    };
    let file = &f;
    file.queue_event(&ev(1)).unwrap();
    file.queue_event(&ev(2)).unwrap();
    assert_eq!(f.poll(POLLIN | POLLRDNORM, None), POLLIN | POLLRDNORM);

    // 40 bytes of room: one whole event, never half of one.
    let mut b40 = [0u8; 40];
    let mut r = vfs::ReadBuf::new(&mut b40);
    assert_eq!(f.read(&s(), &mut r, 0, true), Ok(32));
    assert_eq!(&r.filled()[24..28], &1u32.to_ne_bytes());
    let mut b64 = [0u8; 64];
    let mut r = vfs::ReadBuf::new(&mut b64);
    assert_eq!(f.read(&s(), &mut r, 0, true), Ok(32));
    assert_eq!(&r.filled()[24..28], &2u32.to_ne_bytes());
    assert_eq!(f.poll(POLLIN | POLLRDNORM, None), 0);

    // The per-file event space is bounded.
    let mut n = 0;
    while file.queue_event(&ev(n)).is_ok() {
        n += 1;
    }
    assert_eq!(n, 4096 / 32);
    c.unregister(&s());
}

#[test]
fn unregistering_kills_open_files() {
    use abi::event::POLLHUP;
    let c = card(true, false);
    let f = open(&c);
    c.unregister(&s());
    assert_eq!(f.poll(abi::event::POLLIN, None), POLLHUP);
    let mut a = get_cap_arg(1, 0);
    assert_eq!(call(&f, DRM_IOCTL_GET_CAP, &mut a), Err(Errno::ENODEV));
    let mut buf = [0u8; 8];
    assert_eq!(
        f.read(&s(), &mut vfs::ReadBuf::new(&mut buf), 0, true),
        Err(Errno::ENODEV)
    );
}

// ---- the display ----

use crate::KmsBuilder;
use crate::kms::{
    Connection, ConnectorHw, CrtcHw, EncoderHw, KmsLimits, PlaneHw, PlaneKind, PropKind, PropSpec,
};
use abi::drm::Wire;
use drm_fourcc::{Fourcc, format};
use kms_check::Mode;

/// What the hardware was told, in order.
type Calls = Arc<Mutex<Vec<String>>>;

struct MockCrtc(Calls);
impl CrtcHw for MockCrtc {
    fn commit(&self, u: &crate::kms::CrtcUpdate<'_>) {
        self.0
            .lock()
            .unwrap()
            .push(std::format!("crtc{} active={}", u.index, u.new.active));
    }
}

const PLANE_FORMATS: &[Fourcc] = &[format::XRGB8888, format::ARGB8888];

struct MockPlane(Calls);
impl PlaneHw for MockPlane {
    fn commit(&self, u: &crate::kms::PlaneUpdate<'_>) {
        let fb = u.fb.map_or(0, |f| f.id.0);
        self.0.lock().unwrap().push(std::format!(
            "plane{} fb={fb} shown={}",
            u.index,
            u.visible.shown
        ));
    }
    fn formats(&self) -> &[Fourcc] {
        PLANE_FORMATS
    }
    fn properties(&self) -> &[PropSpec] {
        &[PropSpec {
            name: "zpos",
            kind: PropKind::Range { min: 0, max: 3 },
            default: 1,
            immutable: false,
        }]
    }
}

struct MockEncoder(Calls);
impl EncoderHw for MockEncoder {
    fn kind(&self) -> u32 {
        DRM_MODE_ENCODER_TMDS
    }
    fn enable(&self, _: &Sleepable, crtc: usize, m: &Mode) {
        self.0.lock().unwrap().push(std::format!(
            "enable crtc{crtc} {}x{}",
            m.hdisplay,
            m.vdisplay
        ));
    }
    fn disable(&self, _: &Sleepable) {
        self.0.lock().unwrap().push("disable".into());
    }
}

struct MockConnector;
impl ConnectorHw for MockConnector {
    fn kind(&self) -> u32 {
        DRM_MODE_CONNECTOR_EDP
    }
    fn detect(&self) -> Connection {
        Connection::Connected
    }
    fn modes(&self) -> Vec<Mode> {
        std::vec![Mode {
            clock_khz: 148_500,
            hdisplay: 1920,
            hsync_start: 2008,
            hsync_end: 2052,
            htotal: 2200,
            vdisplay: 1080,
            vsync_start: 1084,
            vsync_end: 1089,
            vtotal: 1125,
            kind: DRM_MODE_TYPE_PREFERRED | DRM_MODE_TYPE_DRIVER,
            ..Mode::default()
        }]
    }
    fn size_mm(&self) -> (u32, u32) {
        (344, 194)
    }
}

/// One display controller, a primary and an overlay plane, an encoder
/// and an embedded DisplayPort connector.
fn mock_display(calls: &Calls) -> crate::kms::Kms {
    let mut b = KmsBuilder::new(KmsLimits {
        min_width: 16,
        max_width: 4096,
        min_height: 16,
        max_height: 4096,
    });
    let c = b.crtc(Arc::new(MockCrtc(calls.clone())));
    b.plane(
        Arc::new(MockPlane(calls.clone())),
        PlaneKind::Primary,
        1 << c,
    );
    b.plane(
        Arc::new(MockPlane(calls.clone())),
        PlaneKind::Overlay,
        1 << c,
    );
    let e = b.encoder(Arc::new(MockEncoder(calls.clone())), 1 << c, 0);
    b.connector(Arc::new(MockConnector), &[e]);
    b.build().unwrap()
}

fn enc<T: Wire>(v: &T) -> Vec<u8> {
    let mut b = std::vec![0u8; T::SIZE];
    v.encode(&mut b);
    b
}

/// Calls a request with a typed argument; returns the argument as the
/// call left it.
fn ctl<T: Wire>(f: &Arc<crate::Open>, req: u32, v: &T) -> Result<T, Errno> {
    let mut b = enc(v);
    call(f, req, &mut b)?;
    Ok(T::decode(&b))
}

fn put(at: u64, bytes: &[u8]) {
    USER.get().unwrap().copy_out(BASE + at, bytes).unwrap();
}

fn get(at: u64, len: usize) -> Vec<u8> {
    let mut v = std::vec![0u8; len];
    USER.get().unwrap().copy_in(&mut v, BASE + at).unwrap();
    v
}

fn ids_at(at: u64, n: usize) -> Vec<u32> {
    get(at, n * 4)
        .chunks(4)
        .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
        .collect()
}

#[test]
fn resources_are_sized_then_fetched() {
    let c = card(true, true);
    let f = open(&c);
    // First call: no room, true counts.
    let r = ctl(&f, DRM_IOCTL_MODE_GETRESOURCES, &DrmModeCardRes::default()).unwrap();
    assert_eq!(
        (
            r.count_crtcs,
            r.count_connectors,
            r.count_encoders,
            r.count_fbs
        ),
        (1, 1, 1, 0)
    );
    assert_eq!(
        (r.min_width, r.max_width, r.min_height, r.max_height),
        (16, 4096, 16, 4096)
    );
    // Second: room at 0x4000.
    let r2 = ctl(
        &f,
        DRM_IOCTL_MODE_GETRESOURCES,
        &DrmModeCardRes {
            crtc_id_ptr: BASE + 0x4000,
            connector_id_ptr: BASE + 0x4100,
            encoder_id_ptr: BASE + 0x4200,
            count_crtcs: 1,
            count_connectors: 1,
            count_encoders: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r2.count_crtcs, 1);
    let crtc = ids_at(0x4000, 1)[0];
    let conn = ids_at(0x4100, 1)[0];
    let enc_id = ids_at(0x4200, 1)[0];
    // Distinct, nonzero object numbers.
    assert!(crtc != 0 && conn != 0 && enc_id != 0);
    assert!(crtc != conn && conn != enc_id && crtc != enc_id);
    // A list too small for the answer is left alone.
    put(0x4300, &[0xee; 8]);
    let small = DrmModeCardRes {
        crtc_id_ptr: BASE + 0x4300,
        count_crtcs: 0,
        ..Default::default()
    };
    let small = ctl(&f, DRM_IOCTL_MODE_GETRESOURCES, &small).unwrap();
    assert_eq!(small.count_crtcs, 1);
    assert_eq!(get(0x4300, 8), [0xee; 8]);
    c.unregister(&s());
}

#[test]
fn the_connector_reports_its_mode() {
    let c = card(true, true);
    let f = open(&c);
    put(0x5000, &[0; 8]);
    let res = ctl(
        &f,
        DRM_IOCTL_MODE_GETRESOURCES,
        &DrmModeCardRes {
            connector_id_ptr: BASE + 0x5000,
            count_connectors: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(res.count_connectors, 1);
    let conn = ids_at(0x5000, 1)[0];

    let ask = |connector_id, modes_ptr, count_modes| DrmModeGetConnector {
        connector_id,
        modes_ptr,
        count_modes,
        ..Default::default()
    };
    let probe = ctl(&f, DRM_IOCTL_MODE_GETCONNECTOR, &ask(conn, 0, 0)).unwrap();
    assert_eq!(probe.count_modes, 1);
    assert_eq!(probe.count_encoders, 1);
    assert_eq!(probe.connection, DRM_MODE_CONNECTED);
    assert_eq!(probe.connector_type, DRM_MODE_CONNECTOR_EDP);
    assert_eq!(probe.connector_type_id, 1);
    assert_eq!((probe.mm_width, probe.mm_height), (344, 194));
    // DPMS and EDID; CRTC_ID is for atomic clients.
    assert_eq!(probe.count_props, 2);

    let full = ctl(
        &f,
        DRM_IOCTL_MODE_GETCONNECTOR,
        &ask(conn, BASE + 0x6000, 1),
    )
    .unwrap();
    assert_eq!(full.count_modes, 1);
    let m = DrmModeModeinfo::decode(&get(0x6000, 68));
    assert_eq!((m.hdisplay, m.vdisplay, m.vrefresh), (1920, 1080, 60));
    assert_eq!(&m.name[..9], b"1920x1080");
    assert_eq!(m.kind & DRM_MODE_TYPE_PREFERRED, DRM_MODE_TYPE_PREFERRED);

    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_GETCONNECTOR, &ask(9999, 0, 0)).err(),
        Some(Errno::ENOENT)
    );
    c.unregister(&s());
}

#[test]
fn planes_are_hidden_until_universal_planes_is_asked_for() {
    let c = card(true, true);
    let f = open(&c);
    let n = ctl(
        &f,
        DRM_IOCTL_MODE_GETPLANERESOURCES,
        &DrmModeGetPlaneRes::default(),
    )
    .unwrap();
    // Only the overlay.
    assert_eq!(n.count_planes, 1);
    let set = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_UNIVERSAL_PLANES,
        value: 1,
    };
    ctl(&f, DRM_IOCTL_SET_CLIENT_CAP, &set).unwrap();
    let n = ctl(
        &f,
        DRM_IOCTL_MODE_GETPLANERESOURCES,
        &DrmModeGetPlaneRes::default(),
    )
    .unwrap();
    assert_eq!(n.count_planes, 2);
    ctl(
        &f,
        DRM_IOCTL_MODE_GETPLANERESOURCES,
        &DrmModeGetPlaneRes {
            plane_id_ptr: BASE + 0x7000,
            count_planes: 2,
        },
    )
    .unwrap();
    let planes = ids_at(0x7000, 2);

    let q = |plane_id, ptr, count| DrmModeGetPlane {
        plane_id,
        format_type_ptr: ptr,
        count_format_types: count,
        ..Default::default()
    };
    let p = ctl(&f, DRM_IOCTL_MODE_GETPLANE, &q(planes[0], 0, 0)).unwrap();
    assert_eq!(p.possible_crtcs, 1);
    assert_eq!(p.count_format_types, 2);
    assert_eq!((p.crtc_id, p.fb_id), (0, 0));
    ctl(&f, DRM_IOCTL_MODE_GETPLANE, &q(planes[0], BASE + 0x7100, 2)).unwrap();
    assert_eq!(ids_at(0x7100, 2), [format::XRGB8888.0, format::ARGB8888.0]);
    c.unregister(&s());
}

/// The (id, value, name) of each of an object's properties.
fn props_of(f: &Arc<crate::Open>, obj: u32, kind: u32) -> Vec<(u32, u64, String)> {
    let n = ctl(
        f,
        DRM_IOCTL_MODE_OBJ_GETPROPERTIES,
        &DrmModeObjGetProperties {
            obj_id: obj,
            obj_type: kind,
            ..Default::default()
        },
    )
    .unwrap()
    .count_props as usize;
    ctl(
        f,
        DRM_IOCTL_MODE_OBJ_GETPROPERTIES,
        &DrmModeObjGetProperties {
            obj_id: obj,
            obj_type: kind,
            props_ptr: BASE + 0x8000,
            prop_values_ptr: BASE + 0x8400,
            count_props: u32::try_from(n).unwrap(),
        },
    )
    .unwrap();
    let ids = ids_at(0x8000, n);
    let vals: Vec<u64> = get(0x8400, n * 8)
        .chunks(8)
        .map(|c| u64::from_ne_bytes(c.try_into().unwrap()))
        .collect();
    ids.iter()
        .zip(vals)
        .map(|(id, v)| {
            let p = ctl(
                f,
                DRM_IOCTL_MODE_GETPROPERTY,
                &DrmModeGetProperty {
                    prop_id: *id,
                    ..Default::default()
                },
            )
            .unwrap();
            let name = p.name.iter().take_while(|b| **b != 0).copied().collect();
            (*id, v, String::from_utf8(name).unwrap())
        })
        .collect()
}

#[test]
fn plane_properties_and_in_formats() {
    let c = card(true, true);
    let f = open(&c);
    let set = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_ATOMIC,
        value: 1,
    };
    ctl(&f, DRM_IOCTL_SET_CLIENT_CAP, &set).unwrap();
    let list = DrmModeGetPlaneRes {
        plane_id_ptr: BASE + 0x7000,
        count_planes: 2,
    };
    ctl(&f, DRM_IOCTL_MODE_GETPLANERESOURCES, &list).unwrap();
    let planes = ids_at(0x7000, 2);
    // Planes are listed primary first, as built.
    let props = props_of(&f, planes[0], DRM_MODE_OBJECT_PLANE);
    let names: Vec<&str> = props.iter().map(|(_, _, n)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "type",
            "FB_ID",
            "CRTC_ID",
            "SRC_X",
            "SRC_Y",
            "SRC_W",
            "SRC_H",
            "CRTC_X",
            "CRTC_Y",
            "CRTC_W",
            "CRTC_H",
            "IN_FORMATS",
            "IN_FENCE_FD",
            "zpos"
        ]
    );
    let value = |n: &str| props.iter().find(|(_, _, x)| x == n).unwrap().1;
    assert_eq!(value("type"), 1, "the first plane is primary");
    assert_eq!(value("zpos"), 1, "a driver property starts at its default");
    let overlay = props_of(&f, planes[1], DRM_MODE_OBJECT_PLANE);
    assert_eq!(overlay.iter().find(|(_, _, n)| n == "type").unwrap().1, 0);

    // `type` is an immutable enum with the three names.
    let prop = |prop_id| {
        let q = DrmModeGetProperty {
            prop_id,
            ..Default::default()
        };
        ctl(&f, DRM_IOCTL_MODE_GETPROPERTY, &q).unwrap()
    };
    let enums = prop(props[0].0);
    assert_eq!(enums.count_enum_blobs, 3);
    assert_eq!(enums.flags & DRM_MODE_PROP_ENUM, DRM_MODE_PROP_ENUM);
    assert_eq!(
        enums.flags & DRM_MODE_PROP_IMMUTABLE,
        DRM_MODE_PROP_IMMUTABLE
    );
    // Atomic-only properties say so.
    let fbp = prop(props[1].0);
    assert_eq!(fbp.flags & DRM_MODE_PROP_ATOMIC, DRM_MODE_PROP_ATOMIC);
    assert_eq!(fbp.flags & DRM_MODE_PROP_OBJECT, DRM_MODE_PROP_OBJECT);

    // IN_FORMATS is a blob holding the formats and a linear modifier.
    let blob_id = u32::try_from(value("IN_FORMATS")).unwrap();
    let size = ctl(
        &f,
        DRM_IOCTL_MODE_GETPROPBLOB,
        &DrmModeGetBlob {
            blob_id,
            ..Default::default()
        },
    )
    .unwrap();
    let blob = ctl(
        &f,
        DRM_IOCTL_MODE_GETPROPBLOB,
        &DrmModeGetBlob {
            blob_id,
            length: size.length,
            data: BASE + 0x9000,
        },
    )
    .unwrap();
    let raw = get(0x9000, blob.length as usize);
    let h = DrmFormatModifierBlob::decode(&raw);
    assert_eq!((h.version, h.count_formats, h.count_modifiers), (1, 2, 1));
    let m = DrmFormatModifier::decode(&raw[h.modifiers_offset as usize..]);
    assert_eq!((m.formats, m.modifier), (0b11, 0));
    c.unregister(&s());
}

#[test]
fn framebuffers() {
    let c = card(true, true);
    let f = open(&c);
    let mut d = create_dumb_arg(64, 128, 32);
    call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut d).unwrap();
    let handle = u32_of(&d, 16);
    let pitch = u32_of(&d, 20);
    assert_eq!(pitch, 512);

    let fb = |w: u32, h: u32, pitch: u32, handle: u32, fmt: Fourcc| {
        let mut a = DrmModeFbCmd2 {
            width: w,
            height: h,
            pixel_format: fmt.0,
            ..Default::default()
        };
        a.handles[0] = handle;
        a.pitches[0] = pitch;
        ctl(&f, DRM_IOCTL_MODE_ADDFB2, &a)
    };
    let x = format::XRGB8888;
    let good = fb(128, 64, 512, handle, x).unwrap();
    assert_ne!(good.fb_id, 0);
    assert_eq!(
        fb(128, 64, 400, handle, x).err(),
        Some(Errno::EINVAL),
        "pitch too small"
    );
    assert_eq!(
        fb(128, 64, 512, handle, Fourcc(0x1111_1111)).err(),
        Some(Errno::EINVAL),
        "unknown format"
    );
    assert_eq!(
        fb(128, 64, 512, 77, x).err(),
        Some(Errno::ENOENT),
        "no such buffer"
    );
    assert_eq!(
        fb(128, 200, 512, handle, x).err(),
        Some(Errno::EINVAL),
        "taller than the buffer"
    );
    assert_eq!(
        fb(8, 8, 512, handle, x).err(),
        Some(Errno::EINVAL),
        "below the device minimum"
    );

    // The file lists its framebuffers.
    let r = ctl(&f, DRM_IOCTL_MODE_GETRESOURCES, &DrmModeCardRes::default()).unwrap();
    assert_eq!(r.count_fbs, 1);
    // Another file cannot remove it; its owner can.
    let other = open(&c);
    let mut id = good.fb_id.to_ne_bytes().to_vec();
    assert_eq!(
        call(&other, DRM_IOCTL_MODE_RMFB, &mut id),
        Err(Errno::ENOENT)
    );
    assert_eq!(call(&f, DRM_IOCTL_MODE_RMFB, &mut id), Ok(0));
    assert_eq!(call(&f, DRM_IOCTL_MODE_RMFB, &mut id), Err(Errno::ENOENT));

    // Closing the file takes its framebuffers along.
    let g = fb(128, 64, 512, handle, x).unwrap();
    let k = c.driver().kms().unwrap();
    assert!(k.fb(kms_check::ObjId(g.fb_id)).is_some());
    drop(f);
    assert!(k.fb(kms_check::ObjId(g.fb_id)).is_none());
    c.unregister(&s());
}

#[test]
fn a_sw_sync_timeline_finishes_its_fences_as_it_is_advanced() {
    use crate::sw_sync::{CREATE_FENCE, INC, Node};
    use vfs::CharDevice;
    setup();
    let line = Node.instance(&s()).unwrap().unwrap();
    let fence_at = |seqno: u32| {
        let mut a = [0u8; 40];
        a[..4].copy_from_slice(&seqno.to_le_bytes());
        line.ioctl_file(&s(), CREATE_FENCE, &mut a, 3).unwrap();
        let fd = i32::from_le_bytes(a[36..40].try_into().unwrap());
        SYNC_FILES.lock().unwrap()[usize::try_from(fd - 201).unwrap()].clone()
    };
    let inc = |n: u32| {
        let mut a = n.to_le_bytes();
        line.ioctl_file(&s(), INC, &mut a, 3).unwrap();
    };
    let (two, zero) = (fence_at(2), fence_at(0));
    assert!(zero.signaled(), "the timeline starts at 0");
    assert!(!two.signaled());
    inc(1);
    assert!(!two.signaled());
    inc(1);
    assert!(two.signaled());
    // A fence still going when the file closes is finished.
    let late = fence_at(100);
    assert!(!late.signaled());
    drop(line);
    assert!(late.signaled());
    // Neither a short argument nor another request.
    let line = Node.instance(&s()).unwrap().unwrap();
    assert_eq!(
        line.ioctl_file(&s(), CREATE_FENCE, &mut [0; 8], 3),
        Err(Errno::EINVAL)
    );
    assert_eq!(line.ioctl_file(&s(), 7, &mut [0; 8], 3), Err(Errno::ENOTTY));
}

#[test]
fn a_framebuffer_is_made_the_old_way_and_read_back() {
    let c = card(true, true);
    let f = open(&c);
    let mut d = create_dumb_arg(64, 128, 32);
    call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut d).unwrap();
    let handle = u32_of(&d, 16);
    let old = DrmModeFbCmd {
        width: 128,
        height: 64,
        pitch: 512,
        bpp: 32,
        depth: 24,
        handle,
        ..Default::default()
    };
    let made = ctl(&f, DRM_IOCTL_MODE_ADDFB, &old).unwrap();
    let bad = DrmModeFbCmd { depth: 8, ..old };
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_ADDFB, &bad).err(),
        Some(Errno::EINVAL)
    );
    let got = ctl(&f, DRM_IOCTL_MODE_GETFB, &made).unwrap();
    assert_eq!((got.bpp, got.depth, got.pitch), (32, 24, 512));
    assert_ne!(got.handle, 0);
    let two = DrmModeFbCmd2 {
        fb_id: made.fb_id,
        ..Default::default()
    };
    let got = ctl(&f, DRM_IOCTL_MODE_GETFB2, &two).unwrap();
    assert_eq!(got.pixel_format, format::XRGB8888.0);
    assert_ne!(got.handles[0], 0);
    // Neither master nor superuser: told of it, not given the buffer.
    let other = open(&c);
    CALLER.set((9, false));
    let got = ctl(&other, DRM_IOCTL_MODE_GETFB, &made).unwrap();
    assert_eq!((got.width, got.handle), (128, 0));
    CALLER.set((1, true));
    // A layout no plane shows, and a layout for a plane that is not there.
    let mut a = DrmModeFbCmd2 {
        width: 128,
        height: 64,
        pixel_format: format::XRGB8888.0,
        flags: DRM_MODE_FB_MODIFIERS,
        ..Default::default()
    };
    a.handles[0] = handle;
    a.pitches[0] = 512;
    a.modifier[0] = u64::MAX;
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_ADDFB2, &a).err(),
        Some(Errno::EINVAL)
    );
    a.modifier = [0, 1, 0, 0];
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_ADDFB2, &a).err(),
        Some(Errno::EINVAL)
    );
    c.unregister(&s());
}

#[test]
fn blobs_belong_to_their_file() {
    let c = card(false, true);
    let f = open(&c);
    put(0xa000, b"hello");
    let make = DrmModeCreateBlob {
        data: BASE + 0xa000,
        length: 5,
        blob_id: 0,
    };
    let b = ctl(&f, DRM_IOCTL_MODE_CREATEPROPBLOB, &make).unwrap();
    assert_ne!(b.blob_id, 0);
    let read = DrmModeGetBlob {
        blob_id: b.blob_id,
        length: 5,
        data: BASE + 0xa100,
    };
    let got = ctl(&f, DRM_IOCTL_MODE_GETPROPBLOB, &read).unwrap();
    assert_eq!(got.length, 5);
    assert_eq!(get(0xa100, 5), b"hello");
    let other = open(&c);
    let kill = DrmModeDestroyBlob { blob_id: b.blob_id };
    assert_eq!(
        ctl(&other, DRM_IOCTL_MODE_DESTROYPROPBLOB, &kill).err(),
        Some(Errno::EPERM)
    );
    ctl(&f, DRM_IOCTL_MODE_DESTROYPROPBLOB, &kill).unwrap();
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_GETPROPBLOB, &read).err(),
        Some(Errno::ENOENT)
    );
    let empty = DrmModeCreateBlob {
        data: BASE,
        length: 0,
        blob_id: 0,
    };
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_CREATEPROPBLOB, &empty).err(),
        Some(Errno::EINVAL)
    );
    c.unregister(&s());
}

#[test]
fn a_card_without_a_display_refuses_display_requests() {
    let c = card(true, false);
    let f = open(&c);
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_GETRESOURCES, &DrmModeCardRes::default()).err(),
        Some(Errno::ENOTTY)
    );
    c.unregister(&s());
}

// ---- commits ----

struct Ids {
    crtc: u32,
    conn: u32,
    primary: u32,
    overlay: u32,
}

/// Turns on universal planes and returns the display's objects.
fn ids(f: &Arc<crate::Open>) -> Ids {
    let set = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_ATOMIC,
        value: 1,
    };
    ctl(f, DRM_IOCTL_SET_CLIENT_CAP, &set).unwrap();
    let r = DrmModeCardRes {
        crtc_id_ptr: BASE + 0xc000,
        connector_id_ptr: BASE + 0xc100,
        count_crtcs: 1,
        count_connectors: 1,
        ..Default::default()
    };
    ctl(f, DRM_IOCTL_MODE_GETRESOURCES, &r).unwrap();
    let list = DrmModeGetPlaneRes {
        plane_id_ptr: BASE + 0xc200,
        count_planes: 2,
    };
    ctl(f, DRM_IOCTL_MODE_GETPLANERESOURCES, &list).unwrap();
    let planes = ids_at(0xc200, 2);
    Ids {
        crtc: ids_at(0xc000, 1)[0],
        conn: ids_at(0xc100, 1)[0],
        primary: planes[0],
        overlay: planes[1],
    }
}

/// A buffer and a framebuffer of `w` by `h`, as a dumb buffer in
/// `XRGB8888`.
fn make_fb(f: &Arc<crate::Open>, w: u32, h: u32) -> u32 {
    let mut d = create_dumb_arg(h, w, 32);
    call(f, DRM_IOCTL_MODE_CREATE_DUMB, &mut d).unwrap();
    let mut a = DrmModeFbCmd2 {
        width: w,
        height: h,
        pixel_format: format::XRGB8888.0,
        ..Default::default()
    };
    a.handles[0] = u32_of(&d, 16);
    a.pitches[0] = u32_of(&d, 20);
    ctl(f, DRM_IOCTL_MODE_ADDFB2, &a).unwrap().fb_id
}

fn mode1080() -> DrmModeModeinfo {
    MockConnector.modes()[0].to_info()
}

/// The legacy way to light the display: one framebuffer on the
/// controller, the connector named.
fn set_crtc(f: &Arc<crate::Open>, i: &Ids, fb: u32) -> Result<DrmModeCrtc, Errno> {
    put(0xd000, &i.conn.to_ne_bytes());
    let a = DrmModeCrtc {
        set_connectors_ptr: BASE + 0xd000,
        count_connectors: 1,
        crtc_id: i.crtc,
        fb_id: fb,
        mode_valid: 1,
        mode: mode1080(),
        ..Default::default()
    };
    ctl(f, DRM_IOCTL_MODE_SETCRTC, &a)
}

fn take(calls: &Calls) -> Vec<String> {
    core::mem::take(&mut *calls.lock().unwrap())
}

fn read_event(f: &Arc<crate::Open>) -> Option<DrmEventVblank> {
    let mut b = [0u8; 64];
    let mut r = vfs::ReadBuf::new(&mut b);
    match f.read(&s(), &mut r, 0, true) {
        Ok(32) => Some(DrmEventVblank {
            base: DrmEvent {
                kind: u32_of(r.filled(), 0),
                length: u32_of(r.filled(), 4),
            },
            user_data: read_u64(r.filled(), 8),
            tv_sec: u32_of(r.filled(), 16),
            tv_usec: u32_of(r.filled(), 20),
            sequence: u32_of(r.filled(), 24),
            crtc_id: u32_of(r.filled(), 28),
        }),
        _ => None,
    }
}

#[test]
fn set_crtc_programs_the_hardware_in_order_and_off_again() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);

    let got = set_crtc(&f, &i, fb).unwrap();
    assert_eq!(got.crtc_id, i.crtc);
    // Planes, then the controller, then the encoder.
    assert_eq!(
        take(&calls),
        [
            std::format!("plane0 fb={fb} shown=true"),
            "crtc0 active=true".into(),
            "enable crtc0 1920x1080".into()
        ]
    );
    let now = ctl(
        &f,
        DRM_IOCTL_MODE_GETCRTC,
        &DrmModeCrtc {
            crtc_id: i.crtc,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((now.mode_valid, now.fb_id), (1, fb));
    assert_eq!(now.mode.hdisplay, 1920);
    let plane = ctl(
        &f,
        DRM_IOCTL_MODE_GETPLANE,
        &DrmModeGetPlane {
            plane_id: i.primary,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((plane.crtc_id, plane.fb_id), (i.crtc, fb));
    let conn = ctl(
        &f,
        DRM_IOCTL_MODE_GETCONNECTOR,
        &DrmModeGetConnector {
            connector_id: i.conn,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(conn.encoder_id != 0, "a connector in use names its encoder");

    // Off: the encoder stops first.
    set_crtc(&f, &i, 0).unwrap();
    assert_eq!(
        take(&calls),
        ["disable", "plane0 fb=0 shown=false", "crtc0 active=false"]
    );
    let now = ctl(
        &f,
        DRM_IOCTL_MODE_GETCRTC,
        &DrmModeCrtc {
            crtc_id: i.crtc,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(now.mode_valid, 0);
    c.unregister(&s());
}

#[test]
fn a_refused_commit_touches_nothing() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    // A buffer smaller than the mode cannot fill it.
    let small = make_fb(&f, 1280, 720);
    assert_eq!(set_crtc(&f, &i, small).err(), Some(Errno::EINVAL));
    // Nor can a mode that is not a mode.
    let fb = make_fb(&f, 1920, 1080);
    let mut bad = DrmModeCrtc {
        crtc_id: i.crtc,
        fb_id: fb,
        mode_valid: 1,
        mode: mode1080(),
        ..Default::default()
    };
    bad.mode.hsync_start = 100;
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_SETCRTC, &bad).err(),
        Some(Errno::EINVAL)
    );
    // An active controller with no connector.
    bad.mode = mode1080();
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_SETCRTC, &bad).err(),
        Some(Errno::EINVAL)
    );
    assert!(take(&calls).is_empty());
    // Unknown objects.
    assert_eq!(
        set_crtc(
            &f,
            &Ids {
                crtc: 9999,
                ..ids_copy(&i)
            },
            fb
        )
        .err(),
        Some(Errno::ENOENT)
    );
    // Only the master changes the display.
    let other = open(&c);
    assert_eq!(set_crtc(&other, &i, fb).err(), Some(Errno::EACCES));
    c.unregister(&s());
}

fn ids_copy(i: &Ids) -> Ids {
    Ids {
        crtc: i.crtc,
        conn: i.conn,
        primary: i.primary,
        overlay: i.overlay,
    }
}

/// The property `name` of `obj`.
fn pid(f: &Arc<crate::Open>, obj: u32, kind: u32, name: &str) -> u32 {
    props_of(f, obj, kind)
        .iter()
        .find(|(_, _, n)| n == name)
        .unwrap()
        .0
}

/// Calls the atomic ioctl with these `(object, [(property, value)])`.
fn atomic(
    f: &Arc<crate::Open>,
    flags: u32,
    user_data: u64,
    changes: &[(u32, Vec<(u32, u64)>)],
) -> Result<DrmModeAtomic, Errno> {
    let objs: Vec<u8> = changes.iter().flat_map(|(o, _)| o.to_ne_bytes()).collect();
    let counts: Vec<u8> = changes
        .iter()
        .flat_map(|(_, p)| u32::try_from(p.len()).unwrap().to_ne_bytes())
        .collect();
    let props: Vec<u8> = changes
        .iter()
        .flat_map(|(_, p)| p.iter().flat_map(|(i, _)| i.to_ne_bytes()))
        .collect();
    let values: Vec<u8> = changes
        .iter()
        .flat_map(|(_, p)| p.iter().flat_map(|(_, v)| v.to_ne_bytes()))
        .collect();
    put(0xe000, &objs);
    put(0xe100, &counts);
    put(0xe200, &props);
    put(0xe400, &values);
    let a = DrmModeAtomic {
        flags,
        count_objs: u32::try_from(changes.len()).unwrap(),
        objs_ptr: BASE + 0xe000,
        count_props_ptr: BASE + 0xe100,
        props_ptr: BASE + 0xe200,
        prop_values_ptr: BASE + 0xe400,
        reserved: 0,
        user_data,
    };
    ctl(f, DRM_IOCTL_MODE_ATOMIC, &a)
}

/// The atomic changes that light the display with `fb`.
fn light(f: &Arc<crate::Open>, i: &Ids, fb: u32) -> Vec<(u32, Vec<(u32, u64)>)> {
    // The mode as a blob.
    put(0xf000, &enc(&mode1080()));
    let blob = ctl(
        f,
        DRM_IOCTL_MODE_CREATEPROPBLOB,
        &DrmModeCreateBlob {
            data: BASE + 0xf000,
            length: 68,
            blob_id: 0,
        },
    )
    .unwrap()
    .blob_id;
    let (c, p, k) = (
        DRM_MODE_OBJECT_CRTC,
        DRM_MODE_OBJECT_PLANE,
        DRM_MODE_OBJECT_CONNECTOR,
    );
    std::vec![
        (
            i.crtc,
            std::vec![
                (pid(f, i.crtc, c, "ACTIVE"), 1),
                (pid(f, i.crtc, c, "MODE_ID"), u64::from(blob))
            ]
        ),
        (
            i.conn,
            std::vec![(pid(f, i.conn, k, "CRTC_ID"), u64::from(i.crtc))]
        ),
        (
            i.primary,
            std::vec![
                (pid(f, i.primary, p, "FB_ID"), u64::from(fb)),
                (pid(f, i.primary, p, "CRTC_ID"), u64::from(i.crtc)),
                (pid(f, i.primary, p, "SRC_X"), 0),
                (pid(f, i.primary, p, "SRC_Y"), 0),
                (pid(f, i.primary, p, "SRC_W"), 1920 << 16),
                (pid(f, i.primary, p, "SRC_H"), 1080 << 16),
                (pid(f, i.primary, p, "CRTC_X"), 0),
                (pid(f, i.primary, p, "CRTC_Y"), 0),
                (pid(f, i.primary, p, "CRTC_W"), 1920),
                (pid(f, i.primary, p, "CRTC_H"), 1080),
            ]
        ),
    ]
}

#[test]
fn atomic_commits_complete_at_the_frame_with_their_event() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    let changes = light(&f, &i, fb);
    let modeset = DRM_MODE_ATOMIC_ALLOW_MODESET;

    // Atomic is a client capability.
    let off = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_ATOMIC,
        value: 0,
    };
    ctl(&f, DRM_IOCTL_SET_CLIENT_CAP, &off).unwrap();
    assert_eq!(atomic(&f, modeset, 0, &changes).err(), Some(Errno::EINVAL));
    let on = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_ATOMIC,
        value: 1,
    };
    ctl(&f, DRM_IOCTL_SET_CLIENT_CAP, &on).unwrap();

    // Turning the display on is a modeset, and must say so.
    assert_eq!(
        atomic(&f, DRM_MODE_ATOMIC_NONBLOCK, 0, &changes).err(),
        Some(Errno::EINVAL)
    );
    // A test commits nothing.
    atomic(&f, modeset | DRM_MODE_ATOMIC_TEST_ONLY, 0, &changes).unwrap();
    assert!(take(&calls).is_empty());
    assert_eq!(
        atomic(
            &f,
            modeset | DRM_MODE_ATOMIC_TEST_ONLY | DRM_MODE_PAGE_FLIP_EVENT,
            0,
            &changes
        )
        .err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        atomic(&f, DRM_MODE_PAGE_FLIP_ASYNC, 0, &[]).err(),
        Some(Errno::EINVAL)
    );

    // The real one returns at once, and its event waits for the frame.
    atomic(
        &f,
        modeset | DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT,
        0xfeed,
        &changes,
    )
    .unwrap();
    assert_eq!(take(&calls).len(), 3);
    assert_eq!(f.poll(abi::event::POLLIN, None), 0);
    assert_eq!(c.driver().kms().unwrap().frames(0), 0);
    fire(c.unit());
    assert_eq!(c.driver().kms().unwrap().frames(0), 1);
    let ev = read_event(&f).expect("a flip event");
    assert_eq!(
        ev.base,
        DrmEvent {
            kind: DRM_EVENT_FLIP_COMPLETE,
            length: 32
        }
    );
    assert_eq!((ev.user_data, ev.crtc_id, ev.sequence), (0xfeed, i.crtc, 1));
    assert_eq!((ev.tv_sec, ev.tv_usec), (5, 0));
    assert!(read_event(&f).is_none());

    // Nothing waits now, so no further frames are timed.
    fire(c.unit());
    assert_eq!(c.driver().kms().unwrap().frames(0), 1);
    c.unregister(&s());
}

#[test]
fn page_flips_wait_their_turn_and_keep_their_size() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    let next = make_fb(&f, 1920, 1080);
    let odd = make_fb(&f, 1280, 720);
    set_crtc(&f, &i, fb).unwrap();
    take(&calls);

    let flip = |fb_id, flags, user_data| {
        let a = DrmModeCrtcPageFlip {
            crtc_id: i.crtc,
            fb_id,
            flags,
            reserved: 0,
            user_data,
        };
        ctl(&f, DRM_IOCTL_MODE_PAGE_FLIP, &a)
    };
    assert_eq!(
        flip(odd, 0, 0).err(),
        Some(Errno::EINVAL),
        "a flip keeps the size"
    );
    assert_eq!(
        flip(next, DRM_MODE_PAGE_FLIP_ASYNC, 0).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(flip(7777, 0, 0).err(), Some(Errno::ENOENT));
    flip(next, DRM_MODE_PAGE_FLIP_EVENT, 7).unwrap();
    assert_eq!(
        take(&calls),
        [
            std::format!("plane0 fb={next} shown=true"),
            "crtc0 active=true".into()
        ]
    );
    // The first has not had its frame: a second must wait, and says so.
    assert_eq!(
        flip(fb, DRM_MODE_PAGE_FLIP_EVENT, 8).err(),
        Some(Errno::EBUSY)
    );
    fire(c.unit());
    let ev = read_event(&f).expect("the first flip's event");
    assert_eq!(ev.user_data, 7);
    // Now it can, and the event of a flip to what is already shown still
    // comes.
    flip(fb, DRM_MODE_PAGE_FLIP_EVENT, 9).unwrap();
    flip_again_is_busy(&f, &i, fb);
    fire(c.unit());
    assert_eq!(read_event(&f).unwrap().user_data, 9);
    // A flip with no event reserves none.
    flip(next, 0, 0).unwrap();
    fire(c.unit());
    assert!(read_event(&f).is_none());
    c.unregister(&s());
}

fn flip_again_is_busy(f: &Arc<crate::Open>, i: &Ids, fb: u32) {
    let a = DrmModeCrtcPageFlip {
        crtc_id: i.crtc,
        fb_id: fb,
        flags: 0,
        reserved: 0,
        user_data: 0,
    };
    assert_eq!(
        ctl(f, DRM_IOCTL_MODE_PAGE_FLIP, &a).err(),
        Some(Errno::EBUSY)
    );
}

#[test]
fn a_flip_whose_file_closed_is_dropped_quietly() {
    let (c, _calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    let next = make_fb(&f, 1920, 1080);
    set_crtc(&f, &i, fb).unwrap();
    let a = DrmModeCrtcPageFlip {
        crtc_id: i.crtc,
        fb_id: next,
        flags: DRM_MODE_PAGE_FLIP_EVENT,
        reserved: 0,
        user_data: 1,
    };
    ctl(&f, DRM_IOCTL_MODE_PAGE_FLIP, &a).unwrap();
    drop(f);
    fire(c.unit());
    c.unregister(&s());
}

/// A cursor plane that says what it is told, with the hot spot properties.
struct MockCursor(Calls);
impl PlaneHw for MockCursor {
    fn commit(&self, u: &crate::kms::PlaneUpdate<'_>) {
        let fb = u.fb.map_or(0, |f| f.id.0);
        self.0.lock().unwrap().push(std::format!(
            "cursor fb={fb} at {},{} hot {},{}",
            u.new.dst.x,
            u.new.dst.y,
            u.new.extra[0].cast_signed(),
            u.new.extra[1].cast_signed()
        ));
    }
    fn formats(&self) -> &[Fourcc] {
        &[format::ARGB8888]
    }
    fn properties(&self) -> &[PropSpec] {
        const HOT: PropKind = PropKind::SignedRange {
            min: i32::MIN as i64,
            max: i32::MAX as i64,
        };
        const SPECS: [PropSpec; 2] = [
            PropSpec {
                name: "HOTSPOT_X",
                kind: HOT,
                default: 0,
                immutable: false,
            },
            PropSpec {
                name: "HOTSPOT_Y",
                kind: HOT,
                default: 0,
                immutable: false,
            },
        ];
        &SPECS
    }
}

#[test]
fn the_older_cursor_calls_use_the_cursor_plane() {
    setup();
    let calls = Calls::default();
    let mut b = KmsBuilder::new(KmsLimits {
        min_width: 16,
        max_width: 4096,
        min_height: 16,
        max_height: 4096,
    });
    let crtc = b.crtc(Arc::new(MockCrtc(calls.clone())));
    b.plane(
        Arc::new(MockPlane(calls.clone())),
        PlaneKind::Primary,
        1 << crtc,
    );
    b.plane(
        Arc::new(MockCursor(calls.clone())),
        PlaneKind::Cursor,
        1 << crtc,
    );
    let e = b.encoder(Arc::new(MockEncoder(calls.clone())), 1 << crtc, 0);
    b.connector(Arc::new(MockConnector), &[e]);
    let c = crate::register(Arc::new(Mock {
        dumb: Some(DumbLimits::default()),
        kms: Some(b.build().unwrap()),
        placement: crate::gem::Placement::SYSTEM_COHERENT,
        cleaned: Arc::default(),
    }))
    .unwrap();
    let f = open(&c);
    let i = ids(&f);
    // The hot spot is for a client that asks, and the ask is for atomic
    // clients.
    let other = open(&c);
    assert_eq!(
        ctl(
            &other,
            DRM_IOCTL_SET_CLIENT_CAP,
            &DrmSetClientCap {
                capability: DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT,
                value: 1
            }
        )
        .err(),
        Some(Errno::EINVAL)
    );
    ctl(
        &f,
        DRM_IOCTL_SET_CLIENT_CAP,
        &DrmSetClientCap {
            capability: DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT,
            value: 1,
        },
    )
    .unwrap();
    let fb = make_fb(&f, 1920, 1080);
    set_crtc(&f, &i, fb).unwrap();
    take(&calls);
    let mut d = create_dumb_arg(64, 64, 32);
    call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut d).unwrap();
    let handle = u32_of(&d, 16);
    let set = DrmModeCursor2 {
        flags: DRM_MODE_CURSOR_BO | DRM_MODE_CURSOR_MOVE,
        crtc_id: i.crtc,
        x: 100,
        y: 50,
        width: 64,
        height: 64,
        handle,
        hot_x: 3,
        hot_y: 4,
    };
    ctl(&f, DRM_IOCTL_MODE_CURSOR2, &set).unwrap();
    let t = take(&calls);
    assert!(t.iter().any(|l| l.ends_with("at 100,50 hot 3,4")), "{t:?}");
    // A move alone keeps the image.
    let mv = DrmModeCursor {
        flags: DRM_MODE_CURSOR_MOVE,
        crtc_id: i.crtc,
        x: -10,
        y: 7,
        ..Default::default()
    };
    ctl(&f, DRM_IOCTL_MODE_CURSOR, &mv).unwrap();
    let t = take(&calls);
    assert!(t.iter().any(|l| l.ends_with("at -10,7 hot 3,4")), "{t:?}");
    // The image goes with a zero handle; a size that is too big, or no
    // flags, is refused.
    let off = DrmModeCursor {
        flags: DRM_MODE_CURSOR_BO,
        crtc_id: i.crtc,
        ..Default::default()
    };
    ctl(&f, DRM_IOCTL_MODE_CURSOR, &off).unwrap();
    assert!(take(&calls).iter().any(|l| l.starts_with("cursor fb=0 ")));
    let big = DrmModeCursor {
        width: 128,
        height: 128,
        handle,
        ..set_one(&set)
    };
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_CURSOR, &big).err(),
        Some(Errno::EINVAL)
    );
    let none = DrmModeCursor {
        flags: 0,
        crtc_id: i.crtc,
        ..Default::default()
    };
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_CURSOR, &none).err(),
        Some(Errno::EINVAL)
    );
    // A card without a cursor plane has no cursor.
    let (plain, _) = card_logged();
    let g = open(&plain);
    let pi = ids(&g);
    let bad = DrmModeCursor {
        flags: DRM_MODE_CURSOR_MOVE,
        crtc_id: pi.crtc,
        ..Default::default()
    };
    assert_eq!(
        ctl(&g, DRM_IOCTL_MODE_CURSOR, &bad).err(),
        Some(Errno::ENXIO)
    );
    drop((f, g, other));
    plain.unregister(&s());
    c.unregister(&s());
}

fn set_one(a: &DrmModeCursor2) -> DrmModeCursor {
    DrmModeCursor {
        flags: DRM_MODE_CURSOR_BO,
        crtc_id: a.crtc_id,
        x: a.x,
        y: a.y,
        width: a.width,
        height: a.height,
        handle: a.handle,
    }
}

#[test]
fn planes_can_be_set_and_clipped() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    set_crtc(&f, &i, fb).unwrap();
    take(&calls);

    // An overlay half off the right edge still shows.
    let small = make_fb(&f, 200, 100);
    let a = DrmModeSetPlane {
        plane_id: i.overlay,
        crtc_id: i.crtc,
        fb_id: small,
        flags: 0,
        crtc_x: 1820,
        crtc_y: 10,
        crtc_w: 200,
        crtc_h: 100,
        src_x: 0,
        src_y: 0,
        src_w: 200 << 16,
        src_h: 100 << 16,
    };
    ctl(&f, DRM_IOCTL_MODE_SETPLANE, &a).unwrap();
    assert_eq!(
        take(&calls),
        [
            std::format!("plane1 fb={small} shown=true"),
            "crtc0 active=true".into()
        ]
    );
    // Wholly off screen: no error, nothing shown.
    let off = DrmModeSetPlane { crtc_x: 5000, ..a };
    ctl(&f, DRM_IOCTL_MODE_SETPLANE, &off).unwrap();
    assert_eq!(
        take(&calls)[0],
        std::format!("plane1 fb={small} shown=false")
    );
    // A source outside its buffer is refused.
    let bad = DrmModeSetPlane {
        src_w: 300 << 16,
        ..a
    };
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_SETPLANE, &bad).err(),
        Some(Errno::EINVAL)
    );
    // Switching it off.
    ctl(
        &f,
        DRM_IOCTL_MODE_SETPLANE,
        &DrmModeSetPlane {
            plane_id: i.overlay,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(take(&calls)[0], "plane1 fb=0 shown=false");
    c.unregister(&s());
}

#[test]
fn power_off_turns_the_controller_off_and_on_again() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    set_crtc(&f, &i, fb).unwrap();
    take(&calls);
    let dpms = pid(&f, i.conn, DRM_MODE_OBJECT_CONNECTOR, "DPMS");
    let set = |v| DrmModeConnectorSetProperty {
        value: v,
        prop_id: dpms,
        connector_id: i.conn,
    };
    ctl(&f, DRM_IOCTL_MODE_SETPROPERTY, &set(DRM_MODE_DPMS_OFF)).unwrap();
    assert_eq!(take(&calls).last().unwrap(), "crtc0 active=false");
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_SETPROPERTY, &set(9)).err(),
        Some(Errno::EINVAL)
    );
    c.unregister(&s());
}

#[test]
fn immutable_and_unknown_properties_are_refused() {
    let (c, _calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let p = DRM_MODE_OBJECT_PLANE;
    let ty = pid(&f, i.primary, p, "type");
    let set = |obj, kind, prop, value| {
        let a = DrmModeObjSetProperty {
            value,
            prop_id: prop,
            obj_id: obj,
            obj_type: kind,
        };
        ctl(&f, DRM_IOCTL_MODE_OBJ_SETPROPERTY, &a)
    };
    assert_eq!(set(i.primary, p, ty, 0).err(), Some(Errno::EINVAL));
    // A property of another object.
    let active = pid(&f, i.crtc, DRM_MODE_OBJECT_CRTC, "ACTIVE");
    assert_eq!(set(i.primary, p, active, 1).err(), Some(Errno::EINVAL));
    assert_eq!(set(i.primary, p, 9999, 1).err(), Some(Errno::EINVAL));
    // A driver property takes only its range.
    let zpos = pid(&f, i.primary, p, "zpos");
    assert_eq!(set(i.primary, p, zpos, 9).err(), Some(Errno::EINVAL));
    set(i.primary, p, zpos, 2).unwrap();
    assert_eq!(
        props_of(&f, i.primary, p)
            .iter()
            .find(|(_, _, n)| n == "zpos")
            .unwrap()
            .1,
        2
    );
    c.unregister(&s());
}

// ---- sharing buffers ----

fn prime(
    f: &Arc<crate::Open>,
    req: u32,
    handle: u32,
    flags: u32,
    fd: i32,
) -> Result<DrmPrimeHandle, Errno> {
    ctl(f, req, &DrmPrimeHandle { handle, flags, fd })
}

/// A dumb buffer of `w` by `h` in `f`: its handle.
fn dumb(f: &Arc<crate::Open>, w: u32, h: u32) -> u32 {
    let mut d = create_dumb_arg(h, w, 32);
    call(f, DRM_IOCTL_MODE_CREATE_DUMB, &mut d).unwrap();
    u32_of(&d, 16)
}

#[test]
fn a_buffer_crosses_to_another_file_through_a_descriptor() {
    let c = card(true, true);
    let a = open(&c);
    let b = open(&c);
    vouch(&a, &b);
    let handle = dumb(&a, 64, 64);
    a.gem(handle)
        .unwrap()
        .with_page(0, &mut |p| p.write(b"abcd"))
        .unwrap();

    let got = prime(
        &a,
        DRM_IOCTL_PRIME_HANDLE_TO_FD,
        handle,
        DRM_CLOEXEC | DRM_RDWR,
        -1,
    )
    .unwrap();
    assert!(got.fd > 100);
    {
        let t = DESCRIPTORS.lock().unwrap();
        let (_, cloexec, rdwr) = &t[usize::try_from(got.fd - 101).unwrap()];
        assert!(*cloexec && *rdwr);
    }
    // Importing it where it came from gives the handle it already has.
    let back = prime(&a, DRM_IOCTL_PRIME_FD_TO_HANDLE, 0, 0, got.fd).unwrap();
    assert_eq!(back.handle, handle);
    // Another file gets a handle of its own for the same memory.
    let there = prime(&b, DRM_IOCTL_PRIME_FD_TO_HANDLE, 0, 0, got.fd).unwrap();
    assert_ne!(there.handle, 0);
    let g = b.gem(there.handle).unwrap();
    assert!(Arc::ptr_eq(&g, &a.gem(handle).unwrap()));
    g.with_page(0, &mut |p| assert_eq!(first(p, 4), b"abcd"))
        .unwrap();
    // Importing twice does not make a second handle.
    assert_eq!(
        prime(&b, DRM_IOCTL_PRIME_FD_TO_HANDLE, 0, 0, got.fd)
            .unwrap()
            .handle,
        there.handle
    );

    // The buffer outlives the handle that made it.
    let mut close = handle.to_ne_bytes().to_vec();
    close.resize(8, 0);
    call(&a, DRM_IOCTL_GEM_CLOSE, &mut close).unwrap();
    g.with_page(0, &mut |p| assert_eq!(first(p, 4), b"abcd"))
        .unwrap();
    c.unregister(&s());
}

#[test]
fn prime_refuses_what_it_cannot_do() {
    let c = card(true, true);
    let f = open(&c);
    let handle = dumb(&f, 16, 16);
    assert_eq!(
        prime(&f, DRM_IOCTL_PRIME_HANDLE_TO_FD, handle, 0x4000, -1).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        prime(&f, DRM_IOCTL_PRIME_HANDLE_TO_FD, 99, 0, -1).err(),
        Some(Errno::ENOENT)
    );
    assert_eq!(
        prime(&f, DRM_IOCTL_PRIME_FD_TO_HANDLE, 0, 1, 101).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        prime(&f, DRM_IOCTL_PRIME_FD_TO_HANDLE, 0, 0, 9999).err(),
        Some(Errno::EBADF)
    );
    // The capability says both directions work.
    let cap = ctl(
        &f,
        DRM_IOCTL_GET_CAP,
        &DrmGetCap {
            capability: DRM_CAP_PRIME,
            value: 0,
        },
    )
    .unwrap();
    assert_eq!(cap.value, DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT);
    c.unregister(&s());
}

#[test]
fn a_buffer_imported_from_another_card_maps_as_itself() {
    // A render card's file holds its own buffer and one imported from a display card (as a
    // render-only driver's scanout buffers are): their offsets must not overlap, or a mapping of
    // one reaches the other.
    let display = card(true, true);
    let render = card(true, false);
    let (fd, fr) = (open(&display), open(&render));
    let theirs = display_buffer(&fd);
    let mine = dumb(&fr, 64, 64);
    let imported = fr.handles.lock().insert(theirs.clone()).unwrap();
    let (a, b) = (fr.gem(mine).unwrap(), fr.gem(imported).unwrap());
    let ends = |g: &crate::gem::Gem| (g.mmap_offset(), g.mmap_offset() + g.size());
    let ((a0, a1), (b0, b1)) = (ends(&a), ends(&b));
    assert!(a1 <= b0 || b1 <= a0, "offsets overlap");
    let pages = b.size() / PAGE_SIZE;
    assert!(Arc::ptr_eq(
        &fr.mmap(b0 / PAGE_SIZE, pages).unwrap(),
        &b.map_range(b0 / PAGE_SIZE, pages).unwrap()
    ));
    display.unregister(&s());
    render.unregister(&s());
}

fn display_buffer(f: &Arc<crate::Open>) -> Arc<crate::gem::Gem> {
    let h = dumb(f, 256, 256);
    f.gem(h).unwrap()
}

#[test]
fn a_descriptor_maps_from_its_own_first_page() {
    let c = card(true, true);
    let f = open(&c);
    let handle = dumb(&f, 64, 128);
    let buf = crate::DmaBuf::new(f.gem(handle).unwrap());
    assert_eq!(buf.size(), 64 * 4 * 128);
    let pages = buf.size() / PAGE_SIZE;
    // Page 0 of the descriptor is the buffer's first page, wherever the
    // buffer sits in its card's file offsets.
    let (_, first) = buf.mapping(0, pages).unwrap();
    assert_eq!(first, f.gem(handle).unwrap().mmap_offset() / PAGE_SIZE);
    let (_, second) = buf.mapping(1, 1).unwrap();
    assert_eq!(second, first + 1);
    assert_eq!(buf.mapping(0, pages + 1).err(), Some(Errno::EINVAL));
    assert_eq!(buf.mapping(pages, 1).err(), Some(Errno::EINVAL));
    c.unregister(&s());
}

#[test]
fn a_framebuffer_drawn_in_place_is_reread_on_a_flip_to_itself_and_on_dirty() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    set_crtc(&f, &i, fb).unwrap();
    take(&calls);

    // The same framebuffer again: nothing about the state changed, but
    // the layer must read it.
    let a = DrmModeCrtcPageFlip {
        crtc_id: i.crtc,
        fb_id: fb,
        flags: 0,
        reserved: 0,
        user_data: 0,
    };
    ctl(&f, DRM_IOCTL_MODE_PAGE_FLIP, &a).unwrap();
    assert_eq!(
        take(&calls),
        [
            std::format!("plane0 fb={fb} shown=true"),
            "crtc0 active=true".into()
        ]
    );
    fire(c.unit());

    // Dirty: the layers showing it read it, and nothing else is touched.
    let dirty = DrmModeFbDirtyCmd {
        fb_id: fb,
        ..Default::default()
    };
    ctl(&f, DRM_IOCTL_MODE_DIRTYFB, &dirty).unwrap();
    assert_eq!(take(&calls), [std::format!("plane0 fb={fb} shown=true")]);
    // A buffer no plane shows costs nothing; an unknown one is refused.
    let other = make_fb(&f, 64, 64);
    ctl(
        &f,
        DRM_IOCTL_MODE_DIRTYFB,
        &DrmModeFbDirtyCmd {
            fb_id: other,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(take(&calls).is_empty());
    let nope = DrmModeFbDirtyCmd {
        fb_id: 9999,
        ..Default::default()
    };
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_DIRTYFB, &nope).err(),
        Some(Errno::ENOENT)
    );
    c.unregister(&s());
}

// ---- where buffers live ----

use crate::gem::{Backing, CacheMode, Placement};

fn card_placed(placement: Placement) -> (Arc<crate::Card>, Arc<Mutex<Vec<u64>>>) {
    setup();
    let cleaned = Arc::<Mutex<Vec<u64>>>::default();
    let c = crate::register(Arc::new(Mock {
        dumb: Some(DumbLimits::default()),
        kms: Some(mock_display(&Calls::default())),
        placement,
        cleaned: cleaned.clone(),
    }))
    .unwrap();
    (c, cleaned)
}

#[test]
fn a_buffer_a_device_does_not_snoop_is_cleaned_before_it_is_shown() {
    // A chip whose display does not snoop the processor's caches.
    let (c, cleaned) = card_placed(Placement::SYSTEM_NONCOHERENT);
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    assert_eq!(f.gem(1).unwrap().placement(), Placement::SYSTEM_NONCOHERENT);
    assert!(
        cleaned.lock().unwrap().is_empty(),
        "making a buffer cleans nothing"
    );
    set_crtc(&f, &i, fb).unwrap();
    // Cleaned in full, once, before the layer reads it.
    let size = 1920u64 * 4 * 1080;
    assert_eq!(*cleaned.lock().unwrap(), [size.next_multiple_of(PAGE_SIZE)]);
    c.unregister(&s());
}

#[test]
fn a_coherent_buffer_needs_no_cleaning() {
    let (c, cleaned) = card_placed(Placement::SYSTEM_COHERENT);
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    set_crtc(&f, &i, fb).unwrap();
    assert!(cleaned.lock().unwrap().is_empty());
    c.unregister(&s());
}

#[test]
fn placements_not_built_yet_are_refused_with_a_clear_error() {
    // A discrete card's own memory, a contiguous run and uncached pages
    // need virtual memory support that is not there.
    for p in [
        Placement {
            backing: Backing::DeviceLocal,
            ..Placement::SYSTEM_COHERENT
        },
        Placement {
            backing: Backing::Contiguous,
            ..Placement::SYSTEM_COHERENT
        },
        Placement {
            cache: CacheMode::Uncached,
            ..Placement::SYSTEM_NONCOHERENT
        },
    ] {
        let (c, _) = card_placed(p);
        let f = open(&c);
        let mut d = create_dumb_arg(16, 16, 32);
        assert_eq!(
            call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut d),
            Err(Errno::EOPNOTSUPP),
            "{p:?}"
        );
        c.unregister(&s());
    }
}

#[test]
fn a_write_combined_buffer_is_mapped_write_combined_and_its_pages_are_uncached_when_made() {
    let (c, _) = card_placed(Placement {
        cache: CacheMode::WriteCombine,
        ..Placement::SYSTEM_COHERENT
    });
    let f = open(&c);
    let mut d = create_dumb_arg(64, 64, 32);
    call(&f, DRM_IOCTL_MODE_CREATE_DUMB, &mut d).unwrap();
    let gem = f.gem(1).unwrap();
    let (object, _) = gem.mapping(0, 1).unwrap();
    assert_eq!(object.memattr(), vm::object::MemAttr::WriteCombining);
    // The page is made when first reached, and gets the cache treatment.
    let before = UNCACHED.load(core::sync::atomic::Ordering::Relaxed);
    gem.with_page(0, &mut |p| p.write(&[1])).unwrap();
    assert!(UNCACHED.load(core::sync::atomic::Ordering::Relaxed) > before);
    c.unregister(&s());
}

// ---- authentication and leases ----

#[test]
fn the_master_vouches_for_a_file_by_its_magic() {
    let c = card(false, true);
    let master = open(&c);
    let guest = open_by_user(&c);
    assert!(master.is_authenticated(), "the master needs no vouching");
    assert!(!guest.is_authenticated());

    let magic = ctl(&guest, DRM_IOCTL_GET_MAGIC, &DrmAuth { magic: 0 })
        .unwrap()
        .magic;
    assert_ne!(magic, 0);
    // The same file gets the same number; another file a different one.
    assert_eq!(
        ctl(&guest, DRM_IOCTL_GET_MAGIC, &DrmAuth { magic: 0 })
            .unwrap()
            .magic,
        magic
    );
    let other = ctl(&master, DRM_IOCTL_GET_MAGIC, &DrmAuth { magic: 0 })
        .unwrap()
        .magic;
    assert_ne!(other, magic);

    // Only the master vouches, and only for a number that was given out.
    assert_eq!(
        ctl(&guest, DRM_IOCTL_AUTH_MAGIC, &DrmAuth { magic }).err(),
        Some(Errno::EACCES)
    );
    assert_eq!(
        ctl(
            &master,
            DRM_IOCTL_AUTH_MAGIC,
            &DrmAuth {
                magic: magic ^ 0x10
            }
        )
        .err(),
        Some(Errno::EINVAL)
    );
    ctl(&master, DRM_IOCTL_AUTH_MAGIC, &DrmAuth { magic }).unwrap();
    assert!(guest.is_authenticated());
    // A number is spent once it is used.
    assert_eq!(
        ctl(&master, DRM_IOCTL_AUTH_MAGIC, &DrmAuth { magic }).err(),
        Some(Errno::EINVAL)
    );
    c.unregister(&s());
}

#[test]
fn leases_are_refused_as_unsupported_so_callers_go_on_without() {
    let c = card(false, true);
    let f = open(&c);
    assert_eq!(
        ctl(
            &f,
            DRM_IOCTL_MODE_CREATE_LEASE,
            &DrmModeCreateLease::default()
        )
        .err(),
        Some(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        ctl(
            &f,
            DRM_IOCTL_MODE_LIST_LESSEES,
            &DrmModeListLessees::default()
        )
        .err(),
        Some(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        ctl(&f, DRM_IOCTL_MODE_GET_LEASE, &DrmModeGetLease::default()).err(),
        Some(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        ctl(
            &f,
            DRM_IOCTL_MODE_REVOKE_LEASE,
            &DrmModeRevokeLease::default()
        )
        .err(),
        Some(Errno::EOPNOTSUPP)
    );
    c.unregister(&s());
}

// ---- frames ----

/// A lit display: the card, its file, and the objects.
fn lit() -> (Arc<crate::Card>, Arc<crate::Open>, Ids) {
    let (c, _calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    let fb = make_fb(&f, 1920, 1080);
    set_crtc(&f, &i, fb).unwrap();
    (c, f, i)
}

fn wait(
    f: &Arc<crate::Open>,
    kind: u32,
    sequence: u32,
    signal: u64,
) -> Result<DrmWaitVblank, Errno> {
    ctl(
        f,
        DRM_IOCTL_WAIT_VBLANK,
        &DrmWaitVblank {
            kind,
            sequence,
            word0: signal,
            word1: 0,
        },
    )
}

#[test]
fn a_blocked_wait_ends_at_its_frame_and_says_when() {
    let (c, f, _) = lit();
    let k = c.driver().kms().unwrap();
    let before = k.frames(0);
    // Zero frames from now returns at once.
    let now = wait(&f, DRM_VBLANK_RELATIVE, 0, 0).unwrap();
    assert_eq!(u64::from(now.sequence), before);
    assert_eq!(k.frames(0), before);
    // Three frames from now: the frame timer is fired for each.
    let r = wait(&f, DRM_VBLANK_RELATIVE, 3, 0).unwrap();
    assert_eq!(u64::from(r.sequence), before + 3);
    assert_eq!(k.frames(0), before + 3);
    // The time is the frame's, in seconds and microseconds.
    assert_eq!((r.word0, r.word1), (5, 0));
    // Absolute: to a count in the future, and one already past, which
    // returns where it is.
    let abs = wait(
        &f,
        DRM_VBLANK_ABSOLUTE,
        u32::try_from(before + 5).unwrap(),
        0,
    )
    .unwrap();
    assert_eq!(u64::from(abs.sequence), before + 5);
    let past = wait(&f, DRM_VBLANK_ABSOLUTE, 1, 0).unwrap();
    assert_eq!(u64::from(past.sequence), before + 5);
    c.unregister(&s());
}

#[test]
fn a_wait_can_be_asked_for_as_an_event() {
    let (c, f, i) = lit();
    let k = c.driver().kms().unwrap();
    let before = k.frames(0);
    let r = wait(&f, DRM_VBLANK_RELATIVE | DRM_VBLANK_EVENT, 2, 0xbeef).unwrap();
    assert_eq!(
        u64::from(r.sequence),
        before + 2,
        "the reply names the frame it will come at"
    );
    assert!(read_event(&f).is_none());
    fire(c.unit());
    assert!(read_event(&f).is_none(), "one frame is not enough");
    fire(c.unit());
    let ev = read_event(&f).expect("the event at the second frame");
    assert_eq!(ev.base.kind, DRM_EVENT_VBLANK);
    assert_eq!((ev.user_data, ev.crtc_id), (0xbeef, i.crtc));
    assert_eq!(u64::from(ev.sequence), before + 2);
    assert_eq!((ev.tv_sec, ev.tv_usec), (5, 0));
    // Nothing waits now, so the timer stops.
    fire(c.unit());
    assert_eq!(k.frames(0), before + 2);
    // An event for a frame already past goes at once.
    wait(&f, DRM_VBLANK_ABSOLUTE | DRM_VBLANK_EVENT, 0, 7).unwrap();
    assert_eq!(read_event(&f).unwrap().user_data, 7);
    c.unregister(&s());
}

#[test]
fn what_a_wait_refuses() {
    let (c, f, _) = lit();
    assert_eq!(
        wait(&f, DRM_VBLANK_RELATIVE | DRM_VBLANK_SIGNAL, 1, 0).err(),
        Some(Errno::EINVAL)
    );
    // The second controller does not exist.
    assert_eq!(
        wait(&f, DRM_VBLANK_RELATIVE | DRM_VBLANK_SECONDARY, 1, 0).err(),
        Some(Errno::EINVAL)
    );
    c.unregister(&s());

    // A controller that is off has no frames to wait for.
    let (c, _calls) = card_logged();
    let g = open(&c);
    ids(&g);
    assert_eq!(
        wait(&g, DRM_VBLANK_RELATIVE, 1, 0).err(),
        Some(Errno::EINVAL)
    );
    c.unregister(&s());
}

fn read_sequence_event(f: &Arc<crate::Open>) -> Option<(u32, u64, i64, u64)> {
    let mut b = [0u8; 64];
    let mut r = vfs::ReadBuf::new(&mut b);
    match f.read(&s(), &mut r, 0, true) {
        Ok(32) => {
            let b = r.filled();
            Some((
                u32_of(b, 0),
                read_u64(b, 8),
                read_u64(b, 16).cast_signed(),
                read_u64(b, 24),
            ))
        }
        _ => None,
    }
}

#[test]
fn sequences_are_counted_and_queued() {
    let (c, f, i) = lit();
    let k = c.driver().kms().unwrap();
    let get = |f: &Arc<crate::Open>| {
        ctl(
            f,
            DRM_IOCTL_CRTC_GET_SEQUENCE,
            &DrmCrtcGetSequence {
                crtc_id: i.crtc,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let start = get(&f);
    assert_eq!(start.active, 1);
    assert_eq!(start.sequence, k.frames(0));

    let queue = |flags, sequence, user_data| {
        let a = DrmCrtcQueueSequence {
            crtc_id: i.crtc,
            flags,
            sequence,
            user_data,
        };
        ctl(&f, DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &a)
    };
    let q = queue(DRM_CRTC_SEQUENCE_RELATIVE, 2, 0x51).unwrap();
    assert_eq!(q.sequence, start.sequence + 2);
    assert_eq!(queue(0x8, 1, 0).err(), Some(Errno::EINVAL), "unknown flags");
    // A count already past is an error, or the next frame if asked.
    assert_eq!(queue(0, 1, 0).err(), Some(Errno::EINVAL));
    let next = queue(DRM_CRTC_SEQUENCE_NEXT_ON_MISS, 1, 0x52).unwrap();
    assert_eq!(next.sequence, start.sequence + 1);

    fire(c.unit());
    let first = read_sequence_event(&f).expect("the next-frame event");
    assert_eq!(
        (first.0, first.1, first.3),
        (DRM_EVENT_CRTC_SEQUENCE, 0x52, start.sequence + 1)
    );
    assert_eq!(first.2, 5_000_000_000, "its time is in nanoseconds");
    fire(c.unit());
    let second = read_sequence_event(&f).expect("the relative event");
    assert_eq!((second.1, second.3), (0x51, start.sequence + 2));
    let end = get(&f);
    assert_eq!(end.sequence, start.sequence + 2);
    assert_eq!(end.sequence_ns, 5_000_000_000);
    c.unregister(&s());
}

/// The master `m` vouches for file `g`.
fn vouch(m: &Arc<crate::Open>, g: &Arc<crate::Open>) {
    let magic = ctl(g, DRM_IOCTL_GET_MAGIC, &DrmAuth { magic: 0 })
        .unwrap()
        .magic;
    ctl(m, DRM_IOCTL_AUTH_MAGIC, &DrmAuth { magic }).unwrap();
}

#[test]
fn sharing_buffers_needs_the_masters_say_so() {
    let c = card(true, true);
    let master = open(&c);
    let guest = open_by_user(&c);
    let handle = dumb(&guest, 16, 16);
    // A file nobody vouched for cannot export or import.
    assert_eq!(
        prime(&guest, DRM_IOCTL_PRIME_HANDLE_TO_FD, handle, 0, -1).err(),
        Some(Errno::EACCES)
    );
    assert_eq!(
        prime(&guest, DRM_IOCTL_PRIME_FD_TO_HANDLE, 0, 0, 101).err(),
        Some(Errno::EACCES)
    );
    // The master needs no vouching; once vouched for, the guest can.
    let h = dumb(&master, 16, 16);
    assert!(prime(&master, DRM_IOCTL_PRIME_HANDLE_TO_FD, h, 0, -1).is_ok());
    vouch(&master, &guest);
    assert!(prime(&guest, DRM_IOCTL_PRIME_HANDLE_TO_FD, handle, 0, -1).is_ok());
    c.unregister(&s());
}

/// The firmware's framebuffer, as a card with nothing else.
struct FirmwareCard;

impl DrmDriver for FirmwareCard {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "simpledrm",
            desc: "Firmware framebuffer",
            date: "20261122",
            major: 1,
            minor: 0,
            patch: 0,
        }
    }
    fn firmware_framebuffer(&self) -> bool {
        true
    }
}

/// A native driver retires the firmware's framebuffer card, and only that
/// one: its node goes and the other card stays.
#[test]
fn retiring_firmware_cards_leaves_the_others() {
    setup();
    let native = card(true, false);
    let fw = crate::register(Arc::new(FirmwareCard)).unwrap();
    assert!(!fw.is_revoked() && !native.is_revoked());
    assert_eq!(crate::retire_firmware_cards(&s()), 1);
    assert!(fw.is_revoked());
    assert!(!native.is_revoked());
    // Nothing left to retire.
    assert_eq!(crate::retire_firmware_cards(&s()), 0);
    native.unregister(&s());
}

/// A card that counts the times a panic told it to show the console.
struct PanicCard(core::sync::atomic::AtomicU32);

impl DrmDriver for PanicCard {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "panic-test",
            desc: "Counts panics",
            date: "20261124",
            major: 0,
            minor: 0,
            patch: 0,
        }
    }
    fn panic_restore(&self) {
        self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// A panic reaches every registered card, and a card that is gone is not
/// asked.
#[test]
fn a_panic_tells_every_card_to_show_the_console() {
    setup();
    let a = Arc::new(PanicCard(core::sync::atomic::AtomicU32::new(0)));
    let b = Arc::new(PanicCard(core::sync::atomic::AtomicU32::new(0)));
    let ca = crate::register(a.clone()).unwrap();
    let cb = crate::register(b.clone()).unwrap();
    crate::panic_restore();
    assert_eq!(a.0.load(core::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(b.0.load(core::sync::atomic::Ordering::Relaxed), 1);
    cb.unregister(&s());
    drop(cb);
    crate::panic_restore();
    assert_eq!(a.0.load(core::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(b.0.load(core::sync::atomic::Ordering::Relaxed), 1);
    ca.unregister(&s());
}

/// A driver with a request of its own that uses the file's context: it makes
/// a buffer, copies a word to the caller, and notes when a file closes.
struct Render {
    closed: Arc<Mutex<Vec<u64>>>,
    seen_files: Arc<Mutex<Vec<u64>>>,
    /// How many times the card's own node was left empty.
    last_closes: Arc<Mutex<u32>>,
}

impl DrmDriver for Render {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "render",
            desc: "A render mock",
            date: "20261124",
            major: 3,
            minor: 64,
            patch: 0,
        }
    }
    fn ioctl_cx(&self, cx: &crate::IoctlCx<'_>, nr: u8, arg: &mut [u8]) -> Result<usize, Errno> {
        self.seen_files.lock().unwrap().push(cx.file_id());
        // The request number counts from the first driver request.
        match nr - abi::drm::DRM_COMMAND_BASE {
            // Make a buffer of the size in the first eight bytes.
            0 => {
                let size = u64::from_le_bytes(arg[..8].try_into().unwrap());
                let (h, g) = cx.new_gem(size, crate::gem::Placement::SYSTEM_COHERENT)?;
                arg[8..12].copy_from_slice(&h.to_le_bytes());
                arg[16..24].copy_from_slice(&g.size().to_le_bytes());
                Ok(0)
            }
            // Close the handle in the first four bytes.
            1 => {
                let h = u32::from_le_bytes(arg[..4].try_into().unwrap());
                cx.close_handle(h).ok_or(Errno::ENOENT).map(|_| 0)
            }
            // Report whether the handle in the first four bytes is the file's.
            2 => {
                let h = u32::from_le_bytes(arg[..4].try_into().unwrap());
                arg[4] = u8::from(cx.gem(h).is_some());
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
        }
    }
    fn file_closed(&self, file: u64) {
        self.closed.lock().unwrap().push(file);
    }
    fn last_close(&self) {
        *self.last_closes.lock().unwrap() += 1;
    }
    fn render(&self) -> bool {
        true
    }
}

fn render_req(nr: u8, len: u32) -> u32 {
    0xc000_0000 | (len << 16) | 0x6400 | u32::from(abi::drm::DRM_COMMAND_BASE + nr)
}

#[test]
fn a_drivers_own_request_gets_the_file_and_its_handles_and_hears_when_the_file_closes() {
    setup();
    let closed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let c = crate::register(Arc::new(Render {
        closed: Arc::clone(&closed),
        seen_files: Arc::clone(&seen),
        last_closes: Arc::default(),
    }))
    .unwrap();
    let a = open(&c);
    let b = open(&c);
    // Make a buffer in file a: the handle is a's.
    let mut arg = [0u8; 24];
    arg[..8].copy_from_slice(&5000u64.to_le_bytes());
    call(&a, render_req(0, 24), &mut arg).unwrap();
    let h = u32::from_le_bytes(arg[8..12].try_into().unwrap());
    assert!(h >= 1);
    // The size is rounded up to whole pages.
    assert_eq!(u64::from_le_bytes(arg[16..24].try_into().unwrap()), 8192);
    let mut q = [0u8; 8];
    q[..4].copy_from_slice(&h.to_le_bytes());
    call(&a, render_req(2, 8), &mut q).unwrap();
    assert_eq!(q[4], 1);
    // File b does not have it.
    let mut q = [0u8; 8];
    q[..4].copy_from_slice(&h.to_le_bytes());
    call(&b, render_req(2, 8), &mut q).unwrap();
    assert_eq!(q[4], 0);
    // The requests saw two different file ids.
    let ids = seen.lock().unwrap().clone();
    assert!(ids.contains(&a.id()) && ids.contains(&b.id()) && a.id() != b.id());
    // Close the handle, then the file: the driver is told.
    let mut x = [0u8; 8];
    x[..4].copy_from_slice(&h.to_le_bytes());
    call(&a, render_req(1, 8), &mut x).unwrap();
    assert_eq!(call(&a, render_req(1, 8), &mut x), Err(Errno::ENOENT));
    let a_id = a.id();
    drop(a);
    assert_eq!(*closed.lock().unwrap(), std::vec![a_id]);
    // A request the driver lacks is "no such ioctl".
    assert_eq!(
        call(&b, render_req(9, 8), &mut [0u8; 8]),
        Err(Errno::ENOTTY)
    );
}

#[test]
fn a_render_file_takes_rendering_requests_and_no_mode_setting_or_mastership() {
    setup();
    let closed = Arc::new(Mutex::new(Vec::new()));
    let c = crate::register(Arc::new(Render {
        closed,
        seen_files: Arc::default(),
        last_closes: Arc::default(),
    }))
    .unwrap();
    let r = c.open_render().unwrap();
    assert!(r.is_render());
    // The driver's own request and the capabilities work.
    let mut arg = [0u8; 24];
    arg[..8].copy_from_slice(&4096u64.to_le_bytes());
    call(&r, render_req(0, 24), &mut arg).unwrap();
    let mut cap = get_cap_arg(abi::drm::DRM_CAP_PRIME, 0);
    call(&r, abi::drm::DRM_IOCTL_GET_CAP, &mut cap).unwrap();
    // Mode setting and mastership are not for it.
    let mut res = [0u8; 64];
    assert_eq!(
        call(&r, abi::drm::DRM_IOCTL_MODE_GETRESOURCES, &mut res),
        Err(Errno::ENOTTY)
    );
    assert_eq!(
        call(&r, abi::drm::DRM_IOCTL_SET_MASTER, &mut []),
        Err(Errno::ENOTTY)
    );
    assert!(!r.is_master());
    // A file on the card node is master as before; a card without a render
    // side has no render node.
    let m = open(&c);
    assert!(!m.is_render());
    assert!(card(false, false).open_render().is_err());
}

#[test]
fn a_synchronisation_object_is_made_signalled_waited_for_and_reset() {
    let c = card(true, true);
    let f = open(&c);
    let req = |nr: u32, size: u32| 0xc000_0000u32 | (size << 16) | (0x64 << 8) | nr;
    // Made unsignalled: no fence in it yet.
    let mut create = [0u8; 8];
    call(&f, req(0xbf, 8), &mut create).unwrap();
    let h = u32::from_le_bytes(create[..4].try_into().unwrap());
    assert_eq!(h, 1);
    put(0x9000, &h.to_le_bytes());
    let wait = |flags: u32, timeout: u64| {
        let mut w = [0u8; 40];
        w[..8].copy_from_slice(&(BASE + 0x9000).to_le_bytes());
        w[8..16].copy_from_slice(&timeout.to_le_bytes());
        w[16..20].copy_from_slice(&1u32.to_le_bytes());
        w[20..24].copy_from_slice(&flags.to_le_bytes());
        call(&f, req(0xc3, 40), &mut w)
    };
    // Nothing to wait for without "wait for submit".
    assert_eq!(wait(0, 6_000_000_000), Err(Errno::EINVAL));
    // With it, the time passes (the test's clock is fixed at 5 s).
    assert_eq!(wait(2, 4_000_000_000), Err(Errno::ETIMEDOUT));
    let mut arr = [0u8; 16];
    arr[..8].copy_from_slice(&(BASE + 0x9000).to_le_bytes());
    arr[8..12].copy_from_slice(&1u32.to_le_bytes());
    call(&f, req(0xc5, 16), &mut arr).unwrap();
    assert_eq!(wait(0, 6_000_000_000), Ok(0));
    call(&f, req(0xc4, 16), &mut arr).unwrap();
    assert_eq!(wait(0, 6_000_000_000), Err(Errno::EINVAL));
    // Made signalled; a handle that is not there; destroyed.
    let mut s = [0u8; 8];
    s[4] = 1;
    call(&f, req(0xbf, 8), &mut s).unwrap();
    let mut d = [0u8; 8];
    d[..4].copy_from_slice(&99u32.to_le_bytes());
    assert_eq!(call(&f, req(0xc0, 8), &mut d), Err(Errno::EINVAL));
    d[..4].copy_from_slice(&h.to_le_bytes());
    call(&f, req(0xc0, 8), &mut d).unwrap();
    assert_eq!(wait(0, 6_000_000_000), Err(Errno::ENOENT));
}

#[test]
fn the_console_comes_back_when_the_last_file_on_the_cards_own_node_closes() {
    setup();
    let lasts = Arc::new(Mutex::new(0u32));
    let c = crate::register(Arc::new(Render {
        closed: Arc::default(),
        seen_files: Arc::default(),
        last_closes: Arc::clone(&lasts),
    }))
    .unwrap();
    let a = open(&c);
    let b = open(&c);
    let r = c.open_render().unwrap();
    // One of two closes: not the last. A render file never counts.
    drop(a);
    assert_eq!(*lasts.lock().unwrap(), 0);
    drop(r);
    assert_eq!(*lasts.lock().unwrap(), 0);
    drop(b);
    assert_eq!(*lasts.lock().unwrap(), 1);
    c.unregister(&s());
}

/// A fence a test finishes by hand, and that wakes whoever asked to be told.
#[derive(Default)]
struct Gate {
    open: std::sync::atomic::AtomicBool,
    wakers: Mutex<Vec<Arc<dyn vfs::event::Wake>>>,
    /// The deadline a waiter gave, and how many times it was told.
    deadline: Mutex<Vec<u64>>,
}

impl Gate {
    fn finish(&self) {
        self.open.store(true, std::sync::atomic::Ordering::SeqCst);
        let ws: Vec<_> = self.wakers.lock().unwrap().drain(..).collect();
        for w in ws {
            w.wake();
        }
    }
}

impl crate::Fence for Gate {
    fn signaled(&self) -> bool {
        self.open.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn wait(&self, _s: &sched::Sleepable, ns: u64) -> bool {
        let end = std::time::Instant::now() + std::time::Duration::from_nanos(ns);
        while !self.signaled() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.signaled()
    }
    fn register(&self, w: &Arc<dyn vfs::event::Wake>) {
        self.wakers.lock().unwrap().push(Arc::clone(w));
    }
    fn set_deadline(&self, ns: u64) {
        self.deadline.lock().unwrap().push(ns);
    }
}

/// Counts the times it was woken.
#[derive(Default)]
struct Counter(std::sync::atomic::AtomicU32);

impl vfs::event::Wake for Counter {
    fn wake(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn a_plane_waits_for_its_in_fence_before_the_commit_and_reads_back_minus_one() {
    let (c, calls) = card_logged();
    let f = open(&c);
    let i = ids(&f);
    ctl(
        &f,
        DRM_IOCTL_SET_CLIENT_CAP,
        &DrmSetClientCap {
            capability: DRM_CLIENT_CAP_ATOMIC,
            value: 1,
        },
    )
    .unwrap();
    let fb = make_fb(&f, 1920, 1080);
    let p = DRM_MODE_OBJECT_PLANE;
    let in_fence = pid(&f, i.primary, p, "IN_FENCE_FD");
    let modeset = DRM_MODE_ATOMIC_ALLOW_MODESET;
    let with = |fd: i64| {
        let mut changes = light(&f, &i, fb);
        changes[2].1.push((in_fence, fd.cast_unsigned()));
        changes
    };
    // A descriptor that names nothing is refused, and nothing is committed.
    assert_eq!(atomic(&f, modeset, 0, &with(77)).err(), Some(Errno::EBADF));
    assert!(take(&calls).is_empty());
    // A fence still running holds the commit until it finishes.
    let gate = Arc::new(Gate::default());
    let sf = crate::SyncFile::new(std::vec![gate.clone() as Arc<dyn crate::Fence>]);
    let fd = {
        let mut t = SYNC_FILES.lock().unwrap();
        t.push(sf);
        200 + i64::try_from(t.len()).unwrap()
    };
    let opener = gate.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        opener.finish();
    });
    let before = std::time::Instant::now();
    atomic(&f, modeset, 0, &with(fd)).unwrap();
    assert!(before.elapsed() >= std::time::Duration::from_millis(40));
    assert!(crate::Fence::signaled(&*gate));
    t.join().unwrap();
    assert!(!take(&calls).is_empty(), "the commit went through");
    // The state does not keep it.
    let v = props_of(&f, i.primary, p)
        .iter()
        .find(|(_, _, n)| n == "IN_FENCE_FD")
        .unwrap()
        .1;
    assert_eq!(v.cast_signed(), -1);
    c.unregister(&s());
}

#[test]
fn a_sync_file_is_readable_once_its_fence_finishes_and_wakes_the_poller() {
    use abi::event::{POLLIN, POLLRDNORM};
    let gate = Arc::new(Gate::default());
    let sf = crate::SyncFile::new(std::vec![gate.clone() as Arc<dyn crate::Fence>]);
    let count = Arc::new(Counter::default());
    let waker: Arc<dyn vfs::event::Wake> = count.clone();
    // Not ready; the poller is recorded.
    assert_eq!(sf.poll(POLLIN | POLLRDNORM, Some(&waker)), 0);
    assert!(!sf.signaled());
    assert_eq!(count.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    gate.finish();
    // The fence announced itself; the poller was woken, and it is ready.
    assert_eq!(count.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(sf.poll(POLLIN | POLLRDNORM, None), POLLIN | POLLRDNORM);
    // A sync file of nothing is done.
    assert!(crate::SyncFile::new(Vec::new()).signaled());
}

#[test]
fn a_merged_sync_file_waits_for_every_fence_and_drops_repeats() {
    use abi::event::POLLIN;
    let (g1, g2) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let a = crate::SyncFile::new(std::vec![g1.clone() as Arc<dyn crate::Fence>]);
    let b = crate::SyncFile::new(std::vec![
        g1.clone() as Arc<dyn crate::Fence>,
        g2.clone() as Arc<dyn crate::Fence>
    ]);
    let m = crate::SyncFile::merge(&a, &b).unwrap();
    assert_eq!(m.len(), 2);
    let count = Arc::new(Counter::default());
    let waker: Arc<dyn vfs::event::Wake> = count.clone();
    assert_eq!(m.poll(POLLIN, Some(&waker)), 0);
    // One of two: not ready, and no wake.
    g1.finish();
    assert_eq!(m.poll(POLLIN, None), 0);
    assert_eq!(count.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    g2.finish();
    assert_eq!(count.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(m.poll(POLLIN, None), POLLIN);
}

#[test]
fn a_synchronisation_object_exports_a_sync_file_and_takes_one_back() {
    let c = card(true, true);
    let f = open(&c);
    let req = |nr: u32, size: u32| 0xc000_0000u32 | (size << 16) | (0x64 << 8) | nr;
    let gate = Arc::new(Gate::default());
    // A syncobj holding the gate's fence (as a driver's submission puts it).
    let mut create = [0u8; 8];
    call(&f, req(0xbf, 8), &mut create).unwrap();
    let h = u32::from_le_bytes(create[..4].try_into().unwrap());
    f.syncobjs
        .lock()
        .get(h)
        .unwrap()
        .set(Some(gate.clone() as Arc<dyn crate::Fence>));
    // Export: handle, flags EXPORT_SYNC_FILE, then the descriptor.
    let mut e = [0u8; 24];
    e[..4].copy_from_slice(&h.to_le_bytes());
    e[4..8].copy_from_slice(&1u32.to_le_bytes());
    call(&f, req(0xc1, 24), &mut e).unwrap();
    let fd = i32::from_le_bytes(e[8..12].try_into().unwrap());
    let sf = SYNC_FILES.lock().unwrap()[usize::try_from(fd - 201).unwrap()].clone();
    assert!(!sf.signaled());
    gate.finish();
    assert!(sf.signaled());
    // A descriptor of the syncobj itself is a different thing; an unknown
    // flag is refused.
    e[4..8].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(call(&f, req(0xc1, 24), &mut e), Ok(0));
    e[4..8].copy_from_slice(&4u32.to_le_bytes());
    assert_eq!(call(&f, req(0xc1, 24), &mut e), Err(Errno::EINVAL));
    // An empty syncobj has nothing to export.
    let mut create = [0u8; 8];
    call(&f, req(0xbf, 8), &mut create).unwrap();
    let empty = u32::from_le_bytes(create[..4].try_into().unwrap());
    let mut e2 = [0u8; 24];
    e2[..4].copy_from_slice(&empty.to_le_bytes());
    e2[4..8].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(call(&f, req(0xc1, 24), &mut e2), Err(Errno::EINVAL));
    // Import into a new syncobj, and into the empty one.
    let mut i = [0u8; 24];
    i[4..8].copy_from_slice(&1u32.to_le_bytes());
    i[8..12].copy_from_slice(&fd.to_le_bytes());
    call(&f, req(0xc2, 24), &mut i).unwrap();
    let new = u32::from_le_bytes(i[..4].try_into().unwrap());
    assert!(
        f.syncobjs
            .lock()
            .get(new)
            .unwrap()
            .fence()
            .unwrap()
            .signaled()
    );
    let mut j = [0u8; 24];
    j[..4].copy_from_slice(&empty.to_le_bytes());
    j[4..8].copy_from_slice(&1u32.to_le_bytes());
    j[8..12].copy_from_slice(&fd.to_le_bytes());
    call(&f, req(0xc2, 24), &mut j).unwrap();
    assert!(f.syncobjs.lock().get(empty).unwrap().fence().is_some());
    // A descriptor that is not one.
    j[8..12].copy_from_slice(&999i32.to_le_bytes());
    assert_eq!(call(&f, req(0xc2, 24), &mut j), Err(Errno::EINVAL));
}

#[test]
fn the_sync_file_requests_merge_and_describe() {
    let (g1, g2) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let a = crate::SyncFile::new(std::vec![g1.clone() as Arc<dyn crate::Fence>]);
    let b = crate::SyncFile::new(std::vec![g2.clone() as Arc<dyn crate::Fence>]);
    setup();
    // The other file is in the mock's table.
    let base = SYNC_FILES.lock().unwrap().len();
    SYNC_FILES.lock().unwrap().push(b.clone());
    let fd2 = i32::try_from(201 + base).unwrap();
    // Merge.
    let mut m = [0u8; 48];
    m[32..36].copy_from_slice(&fd2.to_le_bytes());
    crate::sync_file::ioctl(&a, &s(), abi::drm::SYNC_IOC_MERGE, &mut m).unwrap();
    let out = i32::from_le_bytes(m[36..40].try_into().unwrap());
    let merged = SYNC_FILES.lock().unwrap()[usize::try_from(out - 201).unwrap()].clone();
    assert_eq!(merged.len(), 2);
    // Flags and padding must be zero.
    m[40] = 1;
    assert_eq!(
        crate::sync_file::ioctl(&a, &s(), abi::drm::SYNC_IOC_MERGE, &mut m),
        Err(Errno::EINVAL)
    );
    // Info: the first call says how many; status 0 while going.
    let mut info = [0u8; 56];
    crate::sync_file::ioctl(&merged, &s(), abi::drm::SYNC_IOC_FILE_INFO, &mut info).unwrap();
    assert_eq!(u32_of(&info, 40), 2);
    assert_eq!(u32_of(&info, 32), 0);
    assert_eq!(&info[..4], b"sync");
    // With room for two, they are written (to the mock's user memory).
    info[40..44].copy_from_slice(&2u32.to_le_bytes());
    info[48..56].copy_from_slice(&(BASE + 0xa000).to_le_bytes());
    crate::sync_file::ioctl(&merged, &s(), abi::drm::SYNC_IOC_FILE_INFO, &mut info).unwrap();
    g1.finish();
    g2.finish();
    let mut info = [0u8; 56];
    crate::sync_file::ioctl(&merged, &s(), abi::drm::SYNC_IOC_FILE_INFO, &mut info).unwrap();
    assert_eq!(u32_of(&info, 32), 1);
    // Too little room, and an unknown request.
    info[40..44].copy_from_slice(&1u32.to_le_bytes());
    info[48..56].copy_from_slice(&(BASE + 0xa000).to_le_bytes());
    assert_eq!(
        crate::sync_file::ioctl(&merged, &s(), abi::drm::SYNC_IOC_FILE_INFO, &mut info),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        crate::sync_file::ioctl(&merged, &s(), 0x1234, &mut info),
        Err(Errno::ENOTTY)
    );
}

/// A counter that stands in for an eventfd.
#[derive(Default)]
struct Efd(std::sync::atomic::AtomicU32);

impl crate::Signal for Efd {
    fn signal(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Efd {
    fn count(&self) -> u32 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn sreq(nr: u32, size: u32) -> u32 {
    0xc000_0000u32 | (size << 16) | (0x64 << 8) | nr
}

fn new_obj(f: &Arc<crate::Open>) -> u32 {
    let mut create = [0u8; 8];
    call(f, sreq(0xbf, 8), &mut create).unwrap();
    u32::from_le_bytes(create[..4].try_into().unwrap())
}

#[test]
fn a_timeline_waits_only_for_what_has_not_finished() {
    // A renderer's timeline gains a point a frame. Those that finished
    // are not part of a later wait (each frame's wait would grow with the
    // frames before it) and are not kept, but the query still reports the
    // last of them.
    let c = card(true, true);
    let f = open(&c);
    let h = new_obj(&f);
    let obj = f.syncobjs.lock().get(h).unwrap();
    for p in 1..=2000 {
        obj.add_point(p, Arc::new(crate::Done)).unwrap();
    }
    let gate = Arc::new(Gate::default());
    let as_fence = gate.clone() as Arc<dyn crate::Fence>;
    obj.add_point(2001, Arc::clone(&as_fence)).unwrap();
    let wait = obj.find(2001).unwrap().unwrap();
    assert!(
        Arc::ptr_eq(&wait, &as_fence),
        "the wait is the open fence alone"
    );
    assert!(obj.find(1500).unwrap().unwrap().signaled());
    assert_eq!(obj.query(false), 2000);
    // Past the old limit of kept points: finished ones keep going.
    gate.finish();
    for p in 2002..=6000 {
        obj.add_point(p, Arc::new(crate::Done)).unwrap();
    }
    assert_eq!(obj.query(false), 6000);
    c.unregister(&s());
}

#[test]
fn a_timeline_object_signals_waits_and_answers_queries() {
    let c = card(true, true);
    let f = open(&c);
    let h = new_obj(&f);
    put(0xb000, &h.to_le_bytes());
    // Points 1 and 3 finished by hand, then a fence for 5.
    let gate = Arc::new(Gate::default());
    let obj = f.syncobjs.lock().get(h).unwrap();
    obj.add_point(1, Arc::new(crate::Done)).unwrap();
    obj.add_point(3, Arc::new(crate::Done)).unwrap();
    obj.add_point(5, gate.clone() as Arc<dyn crate::Fence>)
        .unwrap();
    // A point out of order counts as the last (5): it finishes with the gate.
    assert_eq!(obj.add_point(4, Arc::new(crate::Done)), Ok(()));
    // Query: last signalled is 3, last submitted 5.
    put(0xb100, &[0; 8]);
    let mut q = [0u8; 24];
    q[..8].copy_from_slice(&(BASE + 0xb000).to_le_bytes());
    q[8..16].copy_from_slice(&(BASE + 0xb100).to_le_bytes());
    q[16..20].copy_from_slice(&1u32.to_le_bytes());
    call(&f, sreq(0xcb, 24), &mut q).unwrap();
    assert_eq!(u64::from_le_bytes(get(0xb100, 8).try_into().unwrap()), 3);
    q[20..24].copy_from_slice(&1u32.to_le_bytes());
    call(&f, sreq(0xcb, 24), &mut q).unwrap();
    assert_eq!(u64::from_le_bytes(get(0xb100, 8).try_into().unwrap()), 5);
    // Wait for point 3: done. For 4 or 5: the fence at 5, not finished yet.
    let twait = |point: u64, flags: u32, timeout: u64| {
        put(0xb200, &point.to_le_bytes());
        let mut w = [0u8; 48];
        w[..8].copy_from_slice(&(BASE + 0xb000).to_le_bytes());
        w[8..16].copy_from_slice(&(BASE + 0xb200).to_le_bytes());
        w[16..24].copy_from_slice(&timeout.to_le_bytes());
        w[24..28].copy_from_slice(&1u32.to_le_bytes());
        w[28..32].copy_from_slice(&flags.to_le_bytes());
        call(&f, sreq(0xca, 48), &mut w)
    };
    assert_eq!(twait(3, 0, 6_000_000_000), Ok(0));
    assert_eq!(twait(4, 0, 4_000_000_000), Err(Errno::ETIMEDOUT));
    assert_eq!(twait(5, 0, 4_000_000_000), Err(Errno::ETIMEDOUT));
    gate.finish();
    assert_eq!(twait(5, 0, 6_000_000_000), Ok(0));
    // A point past the last is not there; with WAIT_FOR_SUBMIT it is waited for.
    assert_eq!(twait(9, 0, 6_000_000_000), Err(Errno::EINVAL));
    assert_eq!(twait(9, 2, 4_000_000_000), Err(Errno::ETIMEDOUT));
    // Signalling a point makes it so.
    put(0xb300, &9u64.to_le_bytes());
    let mut sig = [0u8; 24];
    sig[..8].copy_from_slice(&(BASE + 0xb000).to_le_bytes());
    sig[8..16].copy_from_slice(&(BASE + 0xb300).to_le_bytes());
    sig[16..20].copy_from_slice(&1u32.to_le_bytes());
    call(&f, sreq(0xcd, 24), &mut sig).unwrap();
    assert_eq!(twait(9, 0, 6_000_000_000), Ok(0));
    // A binary object has no points but 0.
    let b = new_obj(&f);
    f.syncobjs
        .lock()
        .get(b)
        .unwrap()
        .set(Some(Arc::new(crate::Done)));
    assert_eq!(
        f.syncobjs.lock().get(b).unwrap().find(2).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(f.syncobjs.lock().get(b).unwrap().query(false), 0);
}

#[test]
fn a_transfer_copies_a_points_fence_to_another_objects_point() {
    let c = card(true, true);
    let f = open(&c);
    let (src, dst) = (new_obj(&f), new_obj(&f));
    let gate = Arc::new(Gate::default());
    f.syncobjs
        .lock()
        .get(src)
        .unwrap()
        .add_point(7, gate.clone() as Arc<dyn crate::Fence>)
        .unwrap();
    let mut t = [0u8; 32];
    t[..4].copy_from_slice(&src.to_le_bytes());
    t[4..8].copy_from_slice(&dst.to_le_bytes());
    t[8..16].copy_from_slice(&7u64.to_le_bytes());
    t[16..24].copy_from_slice(&2u64.to_le_bytes());
    call(&f, sreq(0xcc, 32), &mut t).unwrap();
    let d = f.syncobjs.lock().get(dst).unwrap();
    assert_eq!(d.query(true), 2);
    assert_eq!(d.query(false), 0);
    gate.finish();
    assert_eq!(d.query(false), 2);
    // To a binary point (0), from a point that is not there.
    t[16..24].copy_from_slice(&0u64.to_le_bytes());
    call(&f, sreq(0xcc, 32), &mut t).unwrap();
    assert!(
        f.syncobjs
            .lock()
            .get(dst)
            .unwrap()
            .fence()
            .unwrap()
            .signaled()
    );
    t[8..16].copy_from_slice(&99u64.to_le_bytes());
    assert_eq!(call(&f, sreq(0xcc, 32), &mut t), Err(Errno::EINVAL));
    // Unknown flags.
    t[24..28].copy_from_slice(&8u32.to_le_bytes());
    assert_eq!(call(&f, sreq(0xcc, 32), &mut t), Err(Errno::EINVAL));
}

#[test]
fn a_synchronisation_object_is_shared_through_a_descriptor() {
    let c = card(true, true);
    let f = open(&c);
    let h = new_obj(&f);
    let mut e = [0u8; 24];
    e[..4].copy_from_slice(&h.to_le_bytes());
    call(&f, sreq(0xc1, 24), &mut e).unwrap();
    let fd = i32::from_le_bytes(e[8..12].try_into().unwrap());
    // Another file imports it: its handle is for the same object.
    let g = open(&c);
    let mut i = [0u8; 24];
    i[8..12].copy_from_slice(&fd.to_le_bytes());
    call(&g, sreq(0xc2, 24), &mut i).unwrap();
    let h2 = u32::from_le_bytes(i[..4].try_into().unwrap());
    let (a, b) = (
        f.syncobjs.lock().get(h).unwrap(),
        g.syncobjs.lock().get(h2).unwrap(),
    );
    assert!(Arc::ptr_eq(&a, &b));
    // A signal through one is seen through the other.
    a.add_point(4, Arc::new(crate::Done)).unwrap();
    assert_eq!(b.query(false), 4);
    // The timeline flag needs a sync file.
    e[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(call(&f, sreq(0xc1, 24), &mut e), Err(Errno::EINVAL));
    i[8..12].copy_from_slice(&999i32.to_le_bytes());
    assert_eq!(call(&g, sreq(0xc2, 24), &mut i), Err(Errno::EINVAL));
}

#[test]
fn a_sync_file_exports_and_imports_at_a_timeline_point() {
    let c = card(true, true);
    let f = open(&c);
    let h = new_obj(&f);
    let gate = Arc::new(Gate::default());
    f.syncobjs
        .lock()
        .get(h)
        .unwrap()
        .add_point(6, gate.clone() as Arc<dyn crate::Fence>)
        .unwrap();
    // Export the fence at point 6 as a sync file.
    let mut e = [0u8; 24];
    e[..4].copy_from_slice(&h.to_le_bytes());
    e[4..8].copy_from_slice(&3u32.to_le_bytes());
    e[16..24].copy_from_slice(&6u64.to_le_bytes());
    call(&f, sreq(0xc1, 24), &mut e).unwrap();
    let fd = i32::from_le_bytes(e[8..12].try_into().unwrap());
    let sf = SYNC_FILES.lock().unwrap()[usize::try_from(fd - 201).unwrap()].clone();
    assert!(!sf.signaled());
    gate.finish();
    assert!(sf.signaled());
    // Import it into another object at point 11.
    let h2 = new_obj(&f);
    let mut i = [0u8; 24];
    i[..4].copy_from_slice(&h2.to_le_bytes());
    i[4..8].copy_from_slice(&3u32.to_le_bytes());
    i[8..12].copy_from_slice(&fd.to_le_bytes());
    i[16..24].copy_from_slice(&11u64.to_le_bytes());
    call(&f, sreq(0xc2, 24), &mut i).unwrap();
    assert_eq!(f.syncobjs.lock().get(h2).unwrap().query(false), 11);
}

#[test]
fn an_eventfd_is_signalled_when_the_fence_has_finished_or_arrived() {
    let c = card(true, true);
    let f = open(&c);
    let h = new_obj(&f);
    let (a, b, d) = (
        Arc::new(Efd::default()),
        Arc::new(Efd::default()),
        Arc::new(Efd::default()),
    );
    let base = EVENTFDS.lock().unwrap().len();
    {
        let mut t = EVENTFDS.lock().unwrap();
        t.push(a.clone());
        t.push(b.clone());
        t.push(d.clone());
    }
    let efd = |n: usize| i32::try_from(401 + base + n).unwrap();
    let ev = |fd: i32, point: u64, flags: u32| {
        let mut e = [0u8; 24];
        e[..4].copy_from_slice(&h.to_le_bytes());
        e[4..8].copy_from_slice(&flags.to_le_bytes());
        e[8..16].copy_from_slice(&point.to_le_bytes());
        e[16..20].copy_from_slice(&fd.to_le_bytes());
        call(&f, sreq(0xcf, 24), &mut e)
    };
    // Waiting for the fence to finish (a), and to arrive (b), on an empty object.
    assert_eq!(ev(efd(0), 0, 0), Ok(0));
    assert_eq!(ev(efd(1), 0, 4), Ok(0));
    assert_eq!((a.count(), b.count()), (0, 0));
    // A fence arrives: b is told, a is not (it has not finished).
    let gate = Arc::new(Gate::default());
    f.syncobjs
        .lock()
        .get(h)
        .unwrap()
        .set(Some(gate.clone() as Arc<dyn crate::Fence>));
    assert_eq!((a.count(), b.count()), (0, 1));
    // It finishes: a is told, once.
    gate.finish();
    assert_eq!((a.count(), b.count()), (1, 1));
    // An already finished fence signals at once; a bad descriptor and a
    // flag that is not one are errors.
    assert_eq!(d.count(), 0);
    assert_eq!(ev(efd(2), 0, 0), Ok(0));
    assert_eq!(d.count(), 1);
    assert_eq!(ev(999, 0, 0), Err(Errno::EBADF));
    assert_eq!(ev(efd(2), 0, 8), Err(Errno::EINVAL));
    // A point a binary object cannot have.
    assert_eq!(ev(efd(2), 5, 0), Err(Errno::EINVAL));
}

#[test]
fn a_dma_buf_exports_the_fences_its_users_wait_for_and_takes_a_sync_files() {
    use abi::drm::{DMA_BUF_IOCTL_EXPORT_SYNC_FILE, DMA_BUF_IOCTL_IMPORT_SYNC_FILE};
    let c = card(true, true);
    let f = open(&c);
    let handle = dumb(&f, 16, 16);
    let buf = crate::DmaBuf::new(f.gem(handle).unwrap());
    let (reader, writer) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    buf.gem()
        .reservation()
        .lock()
        .add(reader.clone() as Arc<dyn crate::Fence>, false, 0);
    buf.gem()
        .reservation()
        .lock()
        .add(writer.clone() as Arc<dyn crate::Fence>, true, 0);
    let export = |flags: u32| {
        let mut a = [0u8; 8];
        a[..4].copy_from_slice(&flags.to_le_bytes());
        crate::dmabuf::ioctl(&buf, &s(), DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut a).map(|_| {
            let fd = i32::from_le_bytes(a[4..8].try_into().unwrap());
            SYNC_FILES.lock().unwrap()[usize::try_from(fd - 201).unwrap()].clone()
        })
    };
    // A reader waits for the writer only; a writer for both.
    let for_read = export(1).unwrap();
    let for_write = export(2).unwrap();
    assert_eq!((for_read.len(), for_write.len()), (1, 2));
    assert!(export(0).is_err());
    assert!(export(4).is_err());
    writer.finish();
    assert!(for_read.signaled());
    assert!(!for_write.signaled());
    reader.finish();
    assert!(for_write.signaled());
    // Everything finished: nothing to wait for.
    assert!(export(3).unwrap().signaled());
    // Import a sync file as a write fence: later readers wait for it, and so
    // does a job's dependency check (it is external).
    let gate = Arc::new(Gate::default());
    let file = crate::SyncFile::new(std::vec![gate.clone() as Arc<dyn crate::Fence>]);
    let fd = {
        let mut t = SYNC_FILES.lock().unwrap();
        t.push(file);
        i32::try_from(200 + t.len()).unwrap()
    };
    let mut a = [0u8; 8];
    a[..4].copy_from_slice(&2u32.to_le_bytes());
    a[4..8].copy_from_slice(&fd.to_le_bytes());
    crate::dmabuf::ioctl(&buf, &s(), DMA_BUF_IOCTL_IMPORT_SYNC_FILE, &mut a).unwrap();
    assert_eq!(
        buf.gem().reservation().lock().blocking(false, None).len(),
        1
    );
    assert_eq!(
        buf.gem().reservation().lock().blocking(true, Some(0)).len(),
        1
    );
    assert!(!export(1).unwrap().signaled());
    gate.finish();
    assert!(export(1).unwrap().signaled());
    // A request that is not one.
    assert_eq!(
        crate::dmabuf::ioctl(&buf, &s(), 0x1234, &mut a),
        Err(Errno::ENOTTY)
    );
}

#[test]
fn a_ring_waits_for_other_rings_and_outsiders_but_not_for_its_own_jobs() {
    let mut r = crate::resv::Reservation::default();
    let (a, b, outside) = (
        Arc::new(Gate::default()),
        Arc::new(Gate::default()),
        Arc::new(Gate::default()),
    );
    r.add(a.clone() as Arc<dyn crate::Fence>, true, 0);
    r.add(b.clone() as Arc<dyn crate::Fence>, true, 1);
    r.add(
        outside.clone() as Arc<dyn crate::Fence>,
        true,
        crate::resv::EXTERNAL,
    );
    // Ring 0 does not wait for itself; ring 1 does not either; a third ring
    // waits for all.
    assert_eq!(r.blocking(true, Some(0)).len(), 2);
    assert_eq!(r.blocking(true, Some(1)).len(), 2);
    assert_eq!(r.blocking(true, Some(2)).len(), 3);
    // An export waits for everything.
    assert_eq!(r.blocking(true, None).len(), 3);
    // Finished fences are not waited for.
    b.finish();
    assert_eq!(r.blocking(true, Some(0)).len(), 1);
    // A reader waits only for writers; this one wrote nothing.
    let mut readers = crate::resv::Reservation::default();
    readers.add(a.clone() as Arc<dyn crate::Fence>, false, 0);
    a.finish();
    assert!(readers.blocking(false, Some(1)).is_empty());
}

#[test]
fn a_wait_tells_the_fences_its_deadline_once() {
    let c = card(true, true);
    let f = open(&c);
    let h = new_obj(&f);
    let gate = Arc::new(Gate::default());
    f.syncobjs
        .lock()
        .get(h)
        .unwrap()
        .set(Some(gate.clone() as Arc<dyn crate::Fence>));
    put(0xc000, &h.to_le_bytes());
    // A wait with a deadline: the fence is told it once, however many times
    // the wait looks again before it times out.
    let wait = |flags: u32, deadline: u64, len: usize| {
        let mut w = std::vec![0u8; len];
        w[..8].copy_from_slice(&(BASE + 0xc000).to_le_bytes());
        w[8..16].copy_from_slice(&4_000_000_000u64.to_le_bytes());
        w[16..20].copy_from_slice(&1u32.to_le_bytes());
        w[20..24].copy_from_slice(&flags.to_le_bytes());
        if len >= 40 {
            w[32..40].copy_from_slice(&deadline.to_le_bytes());
        }
        call(&f, sreq(0xc3, 40), &mut w)
    };
    assert_eq!(wait(8, 5_500_000_000, 40), Err(Errno::ETIMEDOUT));
    assert_eq!(*gate.deadline.lock().unwrap(), std::vec![5_500_000_000]);
    // Without the flag, nothing is passed on; an unknown flag is refused; a
    // request too short for the field is refused.
    assert_eq!(wait(0, 9, 40), Err(Errno::ETIMEDOUT));
    assert_eq!(gate.deadline.lock().unwrap().len(), 1);
    assert_eq!(wait(16, 0, 40), Err(Errno::EINVAL));
    assert_eq!(wait(8, 0, 32), Err(Errno::EINVAL));
}

/// The first `n` bytes of a page.
fn first(p: vm::object::PageBytes<'_>, n: usize) -> Vec<u8> {
    let mut v = std::vec![0; n];
    p.sub(0, n).read(&mut v);
    v
}
