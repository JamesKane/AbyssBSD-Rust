// SPDX-License-Identifier: BSD-2-Clause
//! NVM Express controllers (`nvme`), each namespace published as `ndaN`
//! (FreeBSD 15's default, `hw.nvme.use_nvd=0`).
//!
//! - Attach resets the controller, brings up the admin queue, and runs
//!   admin commands synchronously, polling the admin completion queue:
//!   identify, the number of I/O queues, and one completion and
//!   submission queue pair per CPU (as many as the controller and the
//!   MSI-X vectors allow; one pair on INTx).
//! - Requests become one command each: data described by PRPs (the tag
//!   keeps every segment within one page and page-aligned after the first,
//!   bouncing buffers that are not), a per-command PRP list for longer
//!   transfers.
//! - Completions are reaped per queue in its vector's interrupt thread,
//!   tracking the phase tag; then the class resubmits what was waiting.
//!   A command failed with a retriable status is sent again, up to
//!   `hw.nvme.retry_count` times; a failure is printed as FreeBSD prints
//!   it (the command, then its completion).
//! - A watchdog thread checks the outstanding commands every half second
//!   while there are any (`nvme_qpair_timeout`): a controller reading all
//!   ones or with `CSTS.CFS` set is reset; a command past its deadline
//!   (`dev.nvme.N.timeout_period`, 30 s) first has its queue polled, in
//!   case its interrupt was missed, and if it is still outstanding the
//!   controller is reset. A reset disables the queues (interrupts and new
//!   requests wait), resets and re-enables the controller, identifies it,
//!   creates the I/O queues again, and sends what was outstanding again,
//!   counting a retry (`nvme_io_qpair_enable`); a request out of retries
//!   fails with `EIO`. A reset that fails fails the controller: what it
//!   held fails with `EIO`, and its namespaces are withdrawn (`ENXIO`).
//! - Stop stops the watchdog, withdraws the namespaces, shuts the
//!   controller down normally, disables it, and fails what it still held.
//! - Its namespaces' disks, nodes, and CAM bus come from a configuration
//!   hook, after the boot's attach pass (`nvme_ctrlr_start_config_hook`).
//! - Userland reaches it through `/dev/nvmeN`, `/dev/nvmeNnM`, and CAM's
//!   `nvme` bus (`user.rs`); their pass-through commands run on the same
//!   queues (`pass.rs`).
//!
//! Everything the controller writes is checked: a completion's command ID
//! must name an outstanding command.
//!
//! Behavior reference: sys/dev/nvme/ (nvme_ctrlr.c, nvme_qpair.c,
//! nvme_pci.c, nvme_sysctl.c); the NVM Express Base Specification 2.0 for
//! the registers.

#![no_std]
#![forbid(unsafe_code)]
#![allow(
    clippy::cast_possible_truncation,
    reason = "command fields pack narrower values; queue and vector counts are small"
)]

extern crate alloc;

mod dump;
pub mod fault;
mod pass;
mod status;
mod timeout;
mod user;

pub use timeout::set_tunables;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering, fence};

use abi::errno::Errno;
use abi::sysctl::{ctlflag, ctltype};
use bus::{
    AttachCx, AttachError, Driver, DriverDecl, Ident, Ids, IrqLine, MmioGrant, StartCx, StopCx,
    StopReason,
};
use devtree::ids::PciId;
use irq::Filter;
use pci::bus::PciChild;
use regs::Bytes;
use sched::lock::{LockClass, Mutex};
use sched::{IrqCx, Sleepable, Thread, WaitQueue};
use status::{Outcome, Status};
use storage::{Bio, BioError, BioOp, Disk, DiskInfo, DiskQueues};
use sync::SpinLock;
use sysctl::{Number, Value};
use timeout::{Deadline, Scan};
use vm::dma::{DmaCoherent, DmaConstraints, DmaTag, Mapped, dir};
use vm::object::IoBuf;

/// Controller registers (NVMe 2.0 §3.1).
mod reg {
    pub(crate) const CAP: usize = 0x00;
    pub(crate) const VS: usize = 0x08;
    pub(crate) const INTMS: usize = 0x0c;
    pub(crate) const INTMC: usize = 0x10;
    pub(crate) const CC: usize = 0x14;
    pub(crate) const CSTS: usize = 0x1c;
    pub(crate) const AQA: usize = 0x24;
    pub(crate) const ASQ: usize = 0x28;
    pub(crate) const ACQ: usize = 0x30;
    pub(crate) const DOORBELLS: usize = 0x1000;
}

const CC_EN: u32 = 1;
/// I/O submission and completion entry sizes (2^6, 2^4), 4 KiB pages.
const CC_ENTRIES: u32 = (6 << 16) | (4 << 20);
const CC_SHN_NORMAL: u32 = 1 << 14;
const CSTS_RDY: u32 = 1;
const CSTS_CFS: u32 = 1 << 1;
const CSTS_SHST_DONE: u32 = 2 << 2;
/// What a register reads once the device is gone from the bus
/// (`NVME_GONE`).
const GONE: u32 = u32::MAX;

/// Admin opcodes.
const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
const ADMIN_SET_FEATURES: u8 = 0x09;
/// I/O opcodes.
const IO_FLUSH: u8 = 0x00;
const IO_WRITE: u8 = 0x01;
const IO_READ: u8 = 0x02;
/// Identify CNS values.
const CNS_NAMESPACE: u32 = 0;
const CNS_CONTROLLER: u32 = 1;
const CNS_ACTIVE_NAMESPACES: u32 = 2;
/// Set Features: number of queues.
const FEATURE_QUEUES: u32 = 0x07;

const PAGE: usize = 4096;
const SQE: usize = 64;
const CQE: usize = 16;
const ADMIN_ENTRIES: u16 = 32;
/// I/O queue entries wanted (capped by CAP.MQES).
const IO_ENTRIES: u16 = 256;
/// The largest transfer per request (capped by MDTS): FreeBSD's
/// `MAXPHYS`, so a file system's cluster is one command and one doorbell
/// (each an exit to the hypervisor in a VM).
const MAX_TRANSFER: usize = 1024 * 1024;
/// PRP list bytes per command: one entry per page after the first, so
/// the largest transfer (a page more when it starts mid-page) needs
/// `MAX_TRANSFER / PAGE` entries. A list must not cross a page: the
/// controller takes a page's last entry as a pointer to the next list
/// page (the base specification's PRP list rules), so a crossing list
/// sends the data wherever the following entry points. FreeBSD keeps
/// each tracker's list within a page (`nvme_qpair_construct`); here the
/// lists sit at multiples of their size in page-aligned memory, and the
/// size divides a page.
const PRP_LIST: usize = MAX_TRANSFER / PAGE * 8;
const _: () = assert!(PAGE.is_multiple_of(PRP_LIST));
/// A polled admin command that never completes, or a controller gone.
const ADMIN_FAILED: Status = 0xffff;

static QUEUE_LOCK: LockClass = LockClass::new("nvme queue", 500);
/// Outside everything the configuration hook takes (publishing a disk
/// reads it).
static CONFIG_LOCK: LockClass = LockClass::new("nvme config", 400);
static ADMIN_LOCK: LockClass = LockClass::new("nvme admin", 490);

/// Known controllers' descriptions, as FreeBSD's table has them (vendor,
/// device, description).
const KNOWN: &[(u16, u16, &str)] = &[
    (0x8086, 0x0111, "NVMe Controller"),
    (0x1c58, 0x0003, "HGST SN100"),
    (0x1c58, 0x0023, "WDC SN200"),
    (0x144d, 0xa821, "Samsung PM1725"),
    (0x144d, 0xa822, "Samsung PM1725a"),
    (0x15ad, 0x07f0, "VMware NVMe Controller"),
    (0x1d0f, 0x8061, "Amazon EBS NVMe Controller"),
];

/// A 64-byte submission queue entry.
#[derive(Clone, Copy, Debug, Default)]
struct Command {
    opcode: u8,
    /// Fused operation (a pass-through command's own).
    fuse: u8,
    nsid: u32,
    /// Dwords 2 and 3 (reserved, or command-specific).
    cdw2: u32,
    cdw3: u32,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
}

/// A completion queue entry.
#[derive(Clone, Copy, Debug)]
struct Cpl {
    cid: u16,
    status: Status,
    dw0: u32,
    /// The phase tag it was posted with.
    phase: bool,
}

/// A ring pair's memory and positions.
struct Rings {
    sq: DmaCoherent<u8>,
    cq: DmaCoherent<u8>,
    entries: u16,
    tail: u16,
    head: u16,
    phase: bool,
}

impl Rings {
    fn new(tag: &DmaTag, entries: u16) -> Result<Self, AttachError> {
        let n = usize::from(entries);
        Ok(Self {
            sq: tag
                .coherent::<u8>(n * SQE)
                .map_err(|_| AttachError::NoMemory)?,
            cq: tag
                .coherent::<u8>(n * CQE)
                .map_err(|_| AttachError::NoMemory)?,
            entries,
            tail: 0,
            head: 0,
            phase: true,
        })
    }

    /// Back to the state the controller expects of a new queue
    /// (`nvme_qpair_reset`): both rings empty and zeroed, the phase tag
    /// looked for 1. Only while the controller does not use it.
    fn reset(&mut self) {
        let n = usize::from(self.entries);
        for off in (0..n * SQE).step_by(8) {
            self.sq.write_at::<u64>(off, 0);
        }
        for off in (0..n * CQE).step_by(8) {
            self.cq.write_at::<u64>(off, 0);
        }
        self.tail = 0;
        self.head = 0;
        self.phase = true;
    }

    /// Writes `c` with command ID `cid` at the tail and advances it.
    fn push(&mut self, c: &Command, cid: u16) {
        let at = usize::from(self.tail) * SQE;
        let m = &self.sq;
        m.write_at::<u32>(
            at,
            u32::from(c.opcode) | u32::from(c.fuse) << 8 | u32::from(cid) << 16,
        );
        m.write_at::<u32>(at + 4, c.nsid);
        m.write_at::<u32>(at + 8, c.cdw2);
        m.write_at::<u32>(at + 12, c.cdw3);
        // No metadata.
        m.write_at::<u64>(at + 16, 0);
        m.write_at::<u64>(at + 24, c.prp1);
        m.write_at::<u64>(at + 32, c.prp2);
        m.write_at::<u32>(at + 40, c.cdw10);
        m.write_at::<u32>(at + 44, c.cdw11);
        m.write_at::<u32>(at + 48, c.cdw12);
        m.write_at::<u32>(at + 52, c.cdw13);
        m.write_at::<u32>(at + 56, c.cdw14);
        m.write_at::<u32>(at + 60, c.cdw15);
        self.tail = (self.tail + 1) % self.entries;
    }

    /// The next completion, if the controller has posted one.
    fn pop(&mut self) -> Option<Cpl> {
        let at = usize::from(self.head) * CQE;
        let dw3 = self.cq.read_at::<u32>(at + 12);
        if (dw3 >> 16 & 1 != 0) != self.phase {
            return None;
        }
        // The phase bit before the rest of the entry.
        fence(Ordering::Acquire);
        let cpl = Cpl {
            cid: (dw3 & 0xffff) as u16,
            status: (dw3 >> 17) as u16 & 0x7fff,
            dw0: self.cq.read_at::<u32>(at),
            phase: self.phase,
        };
        self.head += 1;
        if self.head == self.entries {
            self.head = 0;
            self.phase = !self.phase;
        }
        Some(cpl)
    }
}

/// The controller's registers and doorbells.
struct Regs {
    mmio: MmioGrant<Bytes>,
    /// Doorbell stride in bytes.
    stride: usize,
    /// Interrupts by INTx (no MSI-X): the admin queue and the I/O queue
    /// share the one input, which the controller's own mask (`INTMS`,
    /// `INTMC`) holds while either is served.
    intx: bool,
    /// Holders of that mask: the interrupt thread while it reaps
    /// (`nvme_ctrlr_shared_handler`), a polled admin command until its
    /// completion is taken, and attach until it is done. The controller is
    /// unmasked when the last lets go.
    masks: SpinLock<u32>,
}

impl Regs {
    fn read64(&self, off: usize) -> u64 {
        u64::from(self.mmio.read32(off)) | u64::from(self.mmio.read32(off + 4)) << 32
    }

    fn write64(&self, off: usize, v: u64) {
        self.mmio.write32(off, v as u32);
        self.mmio.write32(off + 4, (v >> 32) as u32);
    }

    fn csts(&self) -> u32 {
        self.mmio.read32(reg::CSTS)
    }

    /// Masks the controller's INTx interrupt until [`Regs::unmask`] (no
    /// effect with MSI-X, where `INTMS` is undefined).
    fn mask(&self) {
        if !self.intx {
            return;
        }
        let mut n = self.masks.lock();
        if *n == 0 {
            self.mmio.write32(reg::INTMS, 1);
        }
        *n += 1;
    }

    /// Lets go of a [`Regs::mask`]; the last holder unmasks. (QEMU's
    /// controller was seen holding INTx with nothing left to reap until a
    /// head doorbell was written again; with this masking, as FreeBSD
    /// does it, that state has not been seen.)
    fn unmask(&self) {
        if !self.intx {
            return;
        }
        let mut n = self.masks.lock();
        *n -= 1;
        if *n == 0 {
            self.mmio.write32(reg::INTMC, 1);
        }
    }

    /// Unmasks every vector unless something holds the INTx mask (the end
    /// of attach, or of a reset).
    fn unmask_unheld(&self) {
        let n = self.masks.lock();
        if *n == 0 {
            self.mmio.write32(reg::INTMC, u32::MAX);
        }
    }

    fn sq_doorbell(&self, q: u16, tail: u16) {
        // The new entries reach memory before the controller is told.
        hal::dma::doorbell_barrier();
        self.mmio.write32(
            reg::DOORBELLS + 2 * usize::from(q) * self.stride,
            u32::from(tail),
        );
    }

    fn cq_doorbell(&self, q: u16, head: u16) {
        hal::dma::doorbell_barrier();
        self.mmio.write32(
            reg::DOORBELLS + (2 * usize::from(q) + 1) * self.stride,
            u32::from(head),
        );
    }

    /// Points the controller at the admin rings (it must be disabled).
    fn set_admin(&self, rings: &Rings) {
        let n = u32::from(rings.entries) - 1;
        self.mmio.write32(reg::AQA, n << 16 | n);
        self.write64(reg::ASQ, rings.sq.bus_addr());
        self.write64(reg::ACQ, rings.cq.bus_addr());
    }
}

/// A request's data, mapped for the controller.
enum Data {
    None,
    Read(Mapped<IoBuf, dir::FromDevice>),
    Write(Mapped<IoBuf, dir::ToDevice>),
}

/// What a command was sent for.
enum Req {
    /// A disk's request.
    Bio(Bio),
    /// A pass-through command (`NVME_PASSTHROUGH_CMD`, `XPT_NVME_IO`),
    /// whose sender waits.
    Pass(Arc<pass::Waiter>),
}

/// An outstanding command (FreeBSD's tracker and request).
struct InFlight {
    req: Req,
    data: Data,
    /// The command as sent, to send again.
    cmd: Command,
    /// Times sent again.
    retries: u32,
    deadline: Deadline,
}

impl Data {
    /// The buffer back from the controller.
    fn unmap(self) -> IoBuf {
        match self {
            Data::None => IoBuf::Owned(Vec::new()),
            Data::Read(d) => d.unmap(),
            Data::Write(d) => d.unmap(),
        }
    }
}

impl InFlight {
    /// Ends it: a bio with `r`, a pass-through command with its
    /// completion (`status`, dword 0) from queue `sqid`.
    fn end(
        self,
        out: &mut Reaped,
        r: Result<(), BioError>,
        status: Status,
        dw0: u32,
        sqid: u16,
        cid: u16,
    ) {
        let Self { req, data, .. } = self;
        match req {
            Req::Bio(mut bio) => {
                if !matches!(data, Data::None) {
                    bio.buf = data.unmap();
                }
                out.done.push((bio, r));
            }
            Req::Pass(w) => out.passed.push((
                w,
                pass::Done {
                    status,
                    dw0,
                    sqid,
                    cid,
                    buf: data.unmap(),
                },
            )),
        }
    }
}

/// A queue's recovery state (`recovery_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recovery {
    /// Normal operation.
    None,
    /// Disabled while the controller resets: interrupts are ignored and
    /// new requests wait.
    Waiting,
}

/// One I/O queue pair.
struct IoQueue {
    id: u16,
    rings: Rings,
    /// Per command ID: PRP list space.
    prps: DmaCoherent<u64>,
    slots: Vec<Option<InFlight>>,
    free: Vec<u16>,
    recovery: Recovery,
}

impl IoQueue {
    fn outstanding(&mut self) -> impl Iterator<Item = &mut InFlight> {
        self.slots.iter_mut().flatten()
    }
}

/// A queue's counters (`num_*`), readable without its lock. Each is
/// written only under the queue's lock.
struct QueueStats {
    entries: u32,
    cmds: AtomicU64,
    intr_handler_calls: AtomicU64,
    retries: AtomicU64,
    failures: AtomicU64,
    ignored: AtomicU64,
    recovery_nolock: AtomicU64,
    /// The recovery state as `dev.nvme.N.ioq.M.recovery` shows it.
    recovery: AtomicU32,
}

impl QueueStats {
    fn new(entries: u16) -> Self {
        Self {
            entries: u32::from(entries),
            cmds: AtomicU64::new(0),
            intr_handler_calls: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            ignored: AtomicU64::new(0),
            recovery_nolock: AtomicU64::new(0),
            recovery: AtomicU32::new(0),
        }
    }

    /// Adds `n` (the queue's lock is held: no other writer).
    fn add(a: &AtomicU64, n: u64) {
        // Relaxed: a statistic, one writer.
        a.store(a.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed);
    }

    fn set_recovery(&self, r: Recovery) {
        let v = match r {
            Recovery::None => 0,
            Recovery::Waiting => 1,
        };
        self.recovery.store(v, Ordering::Relaxed);
    }
}

/// A namespace as a disk.
#[derive(Clone)]
struct Namespace {
    nsid: u32,
    /// log2 of the block size.
    shift: u32,
    blocks: u64,
    /// Its world-wide name, from its NGUID or EUI-64.
    lunid: Option<String>,
    /// Its identify data.
    nsdata: Box<[u8; 4096]>,
}

/// The watchdog's state (the qpair callout's `timer_armed`).
struct Watch {
    queue: WaitQueue,
    /// Whether it looks every half second; set by a submission, cleared
    /// when it finds nothing outstanding.
    armed: AtomicBool,
    stopping: AtomicBool,
}

/// What the sysctls read and set.
struct Knobs {
    /// Per I/O queue.
    stats: Vec<QueueStats>,
    /// `dev.nvme.N.timeout_period`, seconds.
    timeout_period: AtomicU32,
    /// `dev.nvme.N.admin_timeout_period`, seconds.
    admin_timeout_period: AtomicU32,
}

impl Knobs {
    /// `admin_timeout_period`, or `timeout_period`.
    fn period(&self, admin: bool) -> &AtomicU32 {
        if admin {
            &self.admin_timeout_period
        } else {
            &self.timeout_period
        }
    }
}

/// What the disks, interrupt handlers, and watchdog share.
pub struct Controller {
    regs: Regs,
    tag: DmaTag,
    /// For queue rings and the dump queue's memory (no boundary).
    rings_tag: DmaTag,
    unit: u32,
    /// Its place in the device tree.
    node: bus::DeviceId,
    queues: Vec<Mutex<IoQueue>>,
    /// The queue pair the controller granted beyond the I/O queues, kept for dumps (docs/DUMP.md
    /// §5): its ID, 0 if there is none.
    spare: AtomicU16,
    /// The dump queue, once a dump device has been configured on this controller.
    dump: SpinLock<Option<Arc<dump::DumpQueue>>>,
    /// The counters and settings the sysctls show (shared with them
    /// apart from the registers, which go with the instance).
    knobs: Arc<Knobs>,
    /// Each queue's MSI-X vector (an index into the lines).
    vectors: Vec<usize>,
    max_transfer: usize,
    disks: SpinLock<Vec<Arc<Disk>>>,
    admin: Mutex<Admin>,
    /// Identify data, for the admin commands.
    identify: DmaCoherent<u8>,
    /// The identify controller data attach read (`cdata`).
    cdata: Box<[u8; 4096]>,
    /// The VS register: the version implemented.
    vs: u32,
    /// The PRP list of an admin pass-through command.
    admin_prp: DmaCoherent<u64>,
    /// CAM's devices for the namespaces.
    cam_devices: SpinLock<Vec<cam::Device>>,
    /// Its CAM bus, once configured.
    cam_bus: SpinLock<Option<cam::Bus>>,
    /// Its device nodes.
    nodes: SpinLock<Vec<String>>,
    /// Whether the controller has stopped: held while its configuration
    /// hook runs, and by stop, so neither runs into the other.
    stopped: Mutex<bool>,
    /// CAP.TO: how long CSTS.RDY may take to change.
    ready_timeout_ms: u64,
    /// `is_failed`: every request fails.
    failed: AtomicBool,
    /// `isr_warned`.
    isr_warned: AtomicBool,
    watch: Watch,
}

impl core::fmt::Debug for Controller {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Controller")
            .field("unit", &self.unit)
            .field("queues", &self.queues.len())
            .finish_non_exhaustive()
    }
}

/// The disk view of one namespace.
struct NsQueues {
    ctrl: Arc<Controller>,
    nsid: u32,
    shift: u32,
}

/// What reaping a queue produced, delivered once its lock is dropped.
#[derive(Default)]
struct Reaped {
    done: Vec<(Bio, Result<(), BioError>)>,
    /// Pass-through commands ended.
    passed: Vec<(Arc<pass::Waiter>, pass::Done)>,
    /// Commands that completed (or were sent again).
    found: usize,
    /// Lines to print.
    notes: Vec<String>,
}

impl Controller {
    /// `nvmeN`.
    fn name(&self) -> String {
        format!("nvme{}", self.unit)
    }

    /// The most commands outstanding at once (`max_hw_pend_io`).
    fn max_pending(&self) -> u32 {
        let per = self
            .knobs
            .stats
            .first()
            .map_or(1, |q| q.entries.saturating_sub(1));
        (per * self.queues.len() as u32 * 3 / 4).max(1)
    }

    fn log(&self, args: core::fmt::Arguments<'_>) {
        bus::manager().log(format_args!("nvme{}: {args}", self.unit));
    }

    /// `nvme_ctrlr_devctl_log`: a console line, and a devctl event.
    fn devctl_log(&self, kind: &str, msg: &str) {
        self.log(format_args!("{msg}"));
        let data = format!("name=\"nvme{}\" {msg}", self.unit);
        bus::manager().notify("nvme", "controller", kind, Some(&data));
    }

    fn admin_timeout_ms(&self) -> u64 {
        u64::from(self.knobs.admin_timeout_period.load(Ordering::Relaxed)) * 1000
    }

    /// The I/O timeout in nanoseconds.
    fn period_ns(&self) -> u64 {
        fault::timeout_override_ns(self.unit).unwrap_or_else(|| {
            u64::from(self.knobs.timeout_period.load(Ordering::Relaxed)) * 1_000_000_000
        })
    }

    fn map(&self, bio: &mut Bio) -> Result<Data, ()> {
        match bio.op {
            BioOp::Flush => Ok(Data::None),
            BioOp::Read => self
                .tag
                .map(core::mem::take(&mut bio.buf))
                .map(Data::Read)
                .map_err(|(buf, _)| bio.buf = buf),
            BioOp::Write => self
                .tag
                .map(core::mem::take(&mut bio.buf))
                .map(Data::Write)
                .map_err(|(buf, _)| bio.buf = buf),
        }
    }

    /// The two lines `nvme_qpair_print_command` and
    /// `nvme_qpair_print_completion` print for a failed command.
    fn note_failure(notes: &mut Vec<String>, sqid: u16, cid: u16, f: &InFlight, cpl: &Cpl) {
        let c = &f.cmd;
        notes.push(format!(
            "{}",
            status::IoCommand {
                opcode: c.opcode,
                sqid,
                cid,
                nsid: c.nsid,
                cdw10: c.cdw10,
                cdw11: c.cdw11,
                cdw12: c.cdw12,
            }
        ));
        notes.push(format!(
            "{}",
            status::Completion {
                status: cpl.status,
                phase: cpl.phase,
                sqid,
                cid,
                cdw0: cpl.dw0,
            }
        ));
    }

    /// Reaps queue `q`'s completions (`nvme_qpair_process_completions`),
    /// from its interrupt handler (`isr`) or the watchdog.
    fn reap(&self, s: &Sleepable, q: usize, isr: bool) -> Reaped {
        let mut out = Reaped::default();
        let stats = &self.knobs.stats[q];
        let mut io = self.queues[q].lock(s);
        if io.recovery != Recovery::None {
            // The queue is disabled for a reset: what completed is sent
            // again once it is enabled.
            QueueStats::add(
                if isr {
                    &stats.recovery_nolock
                } else {
                    &stats.ignored
                },
                1,
            );
            return out;
        }
        if isr {
            QueueStats::add(&stats.intr_handler_calls, 1);
        }
        let limit = timeout::retry_count();
        let (mut any, mut resent) = (false, false);
        while let Some(cpl) = io.rings.pop() {
            any = true;
            let cid = cpl.cid;
            let i = usize::from(cid);
            if io.slots.get(i).is_none_or(Option::is_none) || fault::lose(self.unit) {
                continue;
            }
            let Some(mut f) = io.slots[i].take() else {
                continue;
            };
            out.found += 1;
            let outcome = status::outcome(cpl.status, f.retries, limit);
            if outcome != Outcome::Done {
                // ERROR_PRINT_ALL.
                Self::note_failure(&mut out.notes, io.id, cid, &f, &cpl);
            }
            match outcome {
                Outcome::Done => {
                    io.free.push(cid);
                    f.end(&mut out, Ok(()), cpl.status, cpl.dw0, io.id, cid);
                }
                Outcome::Retry => {
                    QueueStats::add(&stats.retries, 1);
                    f.retries += 1;
                    f.deadline = Deadline::Unset;
                    io.rings.push(&f.cmd, cid);
                    io.slots[i] = Some(f);
                    resent = true;
                }
                Outcome::Fail { exhausted } => {
                    if exhausted {
                        QueueStats::add(&stats.failures, 1);
                    }
                    io.free.push(cid);
                    f.end(&mut out, Err(BioError::Io), cpl.status, cpl.dw0, io.id, cid);
                }
            }
        }
        if any {
            self.regs.cq_doorbell(io.id, io.rings.head);
        }
        if resent {
            QueueStats::add(&stats.cmds, 1);
            self.regs.sq_doorbell(io.id, io.rings.tail);
        }
        out
    }

    /// Prints what a reap noted and completes its requests.
    fn deliver(&self, r: Reaped) {
        for n in &r.notes {
            self.log(format_args!("{n}"));
        }
        for (bio, res) in r.done {
            bio.complete(res);
        }
        for (w, d) in r.passed {
            w.finish(d);
        }
    }

    /// Has the disks resubmit what waits on queue `q`.
    fn resume(&self, s: &Sleepable, q: usize) {
        let disks = self.disks.lock().clone();
        for disk in disks {
            disk.resume(s, q);
        }
    }

    /// Starts the watchdog if it is idle; called with a queue's lock held
    /// after starting commands on it.
    fn arm(&self) -> bool {
        // Relaxed: the queue's lock orders this against the watchdog's
        // look at the queue (see `timeout`); the swap makes one caller
        // the waker.
        !self.watch.armed.load(Ordering::Relaxed) && !self.watch.armed.swap(true, Ordering::Relaxed)
    }

    /// One look at the outstanding commands (`nvme_qpair_timeout`, for
    /// every queue at once; aborts are not used, as `hw.nvme.enable_aborts`
    /// is off by default).
    fn timeout(&self, s: &Sleepable) {
        let w = &self.watch;
        if self.failed.load(Ordering::Acquire) {
            self.log(format_args!(
                "Failed controller, stopping watchdog timeout."
            ));
            w.armed.store(false, Ordering::Relaxed);
            return;
        }
        // Disarmed before looking: a submission the look misses sees it
        // disarmed (the queue's lock orders the two) and wakes the
        // watchdog again.
        w.armed.store(false, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let now = sched::now_ns();
        let period = self.period_ns();
        let mut outstanding = 0;
        let mut expired = Vec::new();
        for (q, m) in self.queues.iter().enumerate() {
            let mut io = m.lock(s);
            let scan = Scan::of(io.outstanding().map(|f| &mut f.deadline), now, period);
            outstanding += scan.outstanding;
            if scan.expired > 0 {
                expired.push(q);
            }
        }
        if outstanding == 0 {
            return;
        }
        w.armed.store(true, Ordering::Relaxed);
        // A controller gone, or failed: reset at once (letting the reset
        // find out whether it is gone for good).
        let csts = self.regs.csts();
        if csts == GONE || csts & CSTS_CFS != 0 {
            self.log(format_args!(
                "Resetting controller due to a timeout{}.",
                if csts == GONE {
                    " and possible hot unplug"
                } else {
                    " and fatal error status"
                }
            ));
            self.reset(s);
            return;
        }
        let mut reset = false;
        for q in expired {
            // A last try, in case the interrupt was missed.
            let r = self.reap(s, q, false);
            let found = r.found;
            self.deliver(r);
            self.resume(s, q);
            if found > 0 && !self.isr_warned.swap(true, Ordering::Relaxed) {
                self.log(format_args!("System interrupt issues?"));
            }
            let mut io = self.queues[q].lock(s);
            if io.outstanding().any(|f| f.deadline.passed(now)) {
                reset = true;
            }
        }
        if reset {
            self.log(format_args!("Resetting controller due to a timeout."));
            self.reset(s);
        }
    }

    /// Waits until CSTS.RDY is `ready`, for at most CAP.TO
    /// (`nvme_ctrlr_wait_for_ready`).
    fn wait_ready(&self, s: &Sleepable, ready: bool) -> Result<(), ()> {
        for _ in 0..self.ready_timeout_ms.max(1) {
            let csts = self.regs.csts();
            if csts == GONE {
                return Err(());
            }
            if (csts & CSTS_RDY != 0) == ready {
                return Ok(());
            }
            sleep_ms(s, 1);
        }
        self.log(format_args!(
            "controller ready did not become {} within {} ms",
            u8::from(ready),
            self.ready_timeout_ms
        ));
        Err(())
    }

    /// Disables and enables the controller, with the admin queue reset
    /// (`nvme_ctrlr_hw_reset`). Fails if it is gone or never ready.
    fn hw_reset(&self, s: &Sleepable, admin: &mut Admin) -> Result<(), ()> {
        let regs = &self.regs;
        // `nvme_ctrlr_disable`: EN and RDY must agree before EN changes.
        let cc = regs.mmio.read32(reg::CC);
        let csts = regs.csts();
        if csts == GONE {
            return Err(());
        }
        if cc & CC_EN != 0 {
            if csts & CSTS_RDY == 0 {
                self.wait_ready(s, true)?;
            }
            regs.mmio.write32(reg::CC, cc & !CC_EN);
        }
        self.wait_ready(s, false)?;
        // `nvme_ctrlr_enable`, with the admin queue as new.
        admin.rings.reset();
        regs.set_admin(&admin.rings);
        // Masked while admin commands are polled (INTx, MSI).
        regs.mmio.write32(reg::INTMS, u32::MAX);
        regs.mmio.write32(reg::CC, CC_EN | CC_ENTRIES);
        self.wait_ready(s, true)?;
        regs.mmio.write32(reg::INTMS, u32::MAX);
        Ok(())
    }

    /// Identifies the controller again and creates the I/O queues again
    /// (`nvme_ctrlr_start` when resetting), empty.
    fn restart(&self, s: &Sleepable, admin: &mut Admin) -> Result<(), &'static str> {
        let regs = &self.regs;
        let t = self.admin_timeout_ms();
        let id = Command {
            opcode: ADMIN_IDENTIFY,
            prp1: self.identify.bus_addr(),
            cdw10: CNS_CONTROLLER,
            ..Command::default()
        };
        admin
            .run(regs, s, &id, t)
            .map_err(|_| "nvme_identify_controller failed!")?;
        let io = self.queues.len() as u32;
        // The spare pair is asked for again, if there was one.
        let spare = u32::from(self.spare.load(Ordering::Acquire) != 0);
        let n = io + spare;
        let dw0 = admin
            .run(
                regs,
                s,
                &Command {
                    opcode: ADMIN_SET_FEATURES,
                    cdw10: FEATURE_QUEUES,
                    cdw11: (n - 1) << 16 | (n - 1),
                    ..Command::default()
                },
                t,
            )
            .map_err(|_| "nvme_ctrlr_set_num_qpairs failed!")?;
        let granted = (dw0 & 0xffff).min(dw0 >> 16) + 1;
        if granted < io {
            return Err("number of I/O queues changed across the reset");
        }
        if granted < n {
            self.log(format_args!(
                "the spare queue pair for dumps was not granted again"
            ));
            self.spare.store(0, Ordering::Release);
            if let Some(q) = self.dump.lock().take() {
                drop(q);
            }
        }
        for (i, m) in self.queues.iter().enumerate() {
            let (qid, cq, sq, entries) = {
                let mut io = m.lock(s);
                io.rings.reset();
                (
                    io.id,
                    io.rings.cq.bus_addr(),
                    io.rings.sq.bus_addr(),
                    io.rings.entries,
                )
            };
            let size = u32::from(entries) - 1;
            let (create_cq, create_sq) = queue_commands(qid, self.vectors[i], size, cq, sq);
            admin
                .run(regs, s, &create_cq, t)
                .map_err(|_| "nvme_create_io_cq failed!")?;
            admin
                .run(regs, s, &create_sq, t)
                .map_err(|_| "nvme_create_io_sq failed!")?;
        }
        self.restart_dump(s, admin);
        regs.unmask_unheld();
        Ok(())
    }

    /// Disables every I/O queue for a reset (`nvme_io_qpair_disable`):
    /// interrupts are ignored, new requests wait, and nothing times out.
    fn disable_queues(&self, s: &Sleepable) {
        self.disable_dump();
        for (q, m) in self.queues.iter().enumerate() {
            let mut io = m.lock(s);
            io.recovery = Recovery::Waiting;
            self.knobs.stats[q].set_recovery(Recovery::Waiting);
            for f in io.outstanding() {
                f.deadline = Deadline::Unset;
            }
        }
    }

    /// Enables queue `q` after a reset (`nvme_io_qpair_enable`): what was
    /// outstanding is aborted, which sends it again unless its retries
    /// are spent; then what waited is resubmitted.
    fn enable_queue(&self, s: &Sleepable, q: usize) {
        let stats = &self.knobs.stats[q];
        let limit = timeout::retry_count();
        let mut r = Reaped::default();
        {
            let mut io = self.queues[q].lock(s);
            let sqid = io.id;
            let held: Vec<u16> = (0..io.slots.len())
                .filter(|&i| io.slots[i].is_some())
                .map(|i| i as u16)
                .collect();
            if !held.is_empty() {
                r.notes.push("aborting outstanding i/o".into());
            }
            let aborted = Cpl {
                cid: 0,
                status: status::make(0, status::SC_ABORTED_BY_REQUEST, false),
                dw0: 0,
                phase: false,
            };
            let mut resent = 0;
            for &cid in &held {
                let i = usize::from(cid);
                let Some(mut f) = io.slots[i].take() else {
                    continue;
                };
                match status::outcome(aborted.status, f.retries, limit) {
                    Outcome::Retry => {
                        QueueStats::add(&stats.retries, 1);
                        f.retries += 1;
                        f.deadline = Deadline::Unset;
                        io.rings.push(&f.cmd, cid);
                        io.slots[i] = Some(f);
                        resent += 1;
                    }
                    other => {
                        // ERROR_PRINT_NO_RETRY.
                        if other == (Outcome::Fail { exhausted: true }) {
                            QueueStats::add(&stats.failures, 1);
                        }
                        Self::note_failure(&mut r.notes, sqid, cid, &f, &Cpl { cid, ..aborted });
                        io.free.push(cid);
                        f.end(&mut r, Err(BioError::Io), aborted.status, 0, sqid, cid);
                    }
                }
            }
            if !held.is_empty() {
                r.notes.push("done aborting outstanding i/o".into());
            }
            io.recovery = Recovery::None;
            stats.set_recovery(Recovery::None);
            if resent > 0 {
                QueueStats::add(&stats.cmds, resent);
                self.regs.sq_doorbell(io.id, io.rings.tail);
            }
        }
        self.deliver(r);
        self.resume(s, q);
    }

    /// Fails the controller (`nvme_ctrlr_fail`): what it holds fails with
    /// `EIO`, and its namespaces are withdrawn.
    fn fail(&self, s: &Sleepable) {
        self.failed.store(true, Ordering::Release);
        let dead = Cpl {
            cid: 0,
            status: status::make(0, status::SC_ABORTED_BY_REQUEST, true),
            dw0: 0,
            phase: false,
        };
        for q in 0..self.queues.len() {
            let mut r = Reaped::default();
            {
                let mut io = self.queues[q].lock(s);
                let sqid = io.id;
                for i in 0..io.slots.len() {
                    let Some(f) = io.slots[i].take() else {
                        continue;
                    };
                    if r.done.is_empty() && r.passed.is_empty() {
                        r.notes.push("failing outstanding i/o".into());
                    }
                    let cid = i as u16;
                    Self::note_failure(&mut r.notes, sqid, cid, &f, &Cpl { cid, ..dead });
                    io.free.push(cid);
                    f.end(&mut r, Err(BioError::Io), dead.status, 0, sqid, cid);
                }
            }
            self.deliver(r);
        }
        // The namespaces go (`nvme_sim_fail_all_ns`): what waits on them
        // fails, and so does anything sent to them later; CAM loses its
        // devices. Taken in their own statements: no spinlock held while
        // withdrawing.
        let devices = core::mem::take(&mut *self.cam_devices.lock());
        for d in devices {
            d.remove(s);
        }
        let disks = core::mem::take(&mut *self.disks.lock());
        for disk in disks {
            storage::withdraw(s, &disk);
        }
    }

    /// Resets the controller and sends what it held again
    /// (`nvme_ctrlr_reset_task`), or fails it.
    fn reset(&self, s: &Sleepable) {
        let mut admin = self.admin.lock(s);
        self.devctl_log("RESET", "event=\"start\"");
        self.disable_queues(s);
        let ok = match self.hw_reset(s, &mut admin) {
            Ok(()) => {
                self.devctl_log("RESET", "event=\"success\"");
                match self.restart(s, &mut admin) {
                    Ok(()) => true,
                    Err(why) => {
                        self.log(format_args!("{why}"));
                        false
                    }
                }
            }
            Err(()) => {
                self.devctl_log("RESET", "event=\"timed_out\"");
                false
            }
        };
        // The disks' locks come before the admin lock.
        drop(admin);
        if ok {
            for q in 0..self.queues.len() {
                self.enable_queue(s, q);
            }
        } else {
            self.fail(s);
        }
    }
}

/// Whether `segs` follow the PRP rules: every segment after the first
/// starts page-aligned, and every one but the last ends at a page
/// boundary; and whether a list of `max` entries holds them.
fn prp_shaped(segs: &[vm::dma::Segment], max: usize) -> bool {
    segs.len() <= max + 1
        && segs.iter().enumerate().all(|(i, g)| {
            (i == 0 || g.bus % PAGE as u64 == 0)
                && (i + 1 == segs.len() || (g.bus + g.len) % PAGE as u64 == 0)
        })
}

/// PRP entries 1 and 2 for `segs` (PRP-shaped), entries past the second
/// written to `list` from entry `base`.
fn prp_pair(segs: &[vm::dma::Segment], list: &DmaCoherent<u64>, base: usize) -> (u64, u64) {
    match segs {
        [] => (0, 0),
        [a] => (a.bus, 0),
        [a, b] => (a.bus, b.bus),
        [a, rest @ ..] => {
            for (i, g) in rest.iter().enumerate() {
                list.write(base + i, g.bus);
            }
            (a.bus, list.bus_addr() + (base * 8) as u64)
        }
    }
}

/// The admin commands creating I/O queue `qid`'s completion and
/// submission queues of `size + 1` entries, interrupting on `vector`.
fn queue_commands(qid: u16, vector: usize, size: u32, cq: u64, sq: u64) -> (Command, Command) {
    (
        Command {
            opcode: ADMIN_CREATE_CQ,
            prp1: cq,
            cdw10: size << 16 | u32::from(qid),
            // Interrupts enabled, physically contiguous.
            cdw11: (vector as u32) << 16 | 0b11,
            ..Command::default()
        },
        Command {
            opcode: ADMIN_CREATE_SQ,
            prp1: sq,
            cdw10: size << 16 | u32::from(qid),
            cdw11: u32::from(qid) << 16 | 1,
            ..Command::default()
        },
    )
}

impl DiskQueues for NsQueues {
    fn queues(&self) -> usize {
        self.ctrl.queues.len()
    }

    /// `ndaioctl`: the namespace's controller and ID, and pass-through
    /// commands as I/O commands.
    fn ioctl(&self, s: &Sleepable, req: u32, arg: &mut [u8]) -> Option<Result<(), Errno>> {
        Some(user::nda_ioctl(&self.ctrl, self.nsid, s, req, arg))
    }

    /// The spare queue pair, if the controller granted one (docs/DUMP.md §5).
    fn dump_target(&self, s: &Sleepable) -> Option<Box<dyn storage::dump::DumpTarget>> {
        dump::target(&self.ctrl, s, self.nsid, self.shift)
    }

    fn submit(&self, s: &Sleepable, q: usize, bios: &mut Vec<Bio>) {
        let ctrl = &self.ctrl;
        let qi = q % ctrl.queues.len();
        if ctrl.failed.load(Ordering::Acquire) {
            // `_nvme_qpair_submit_request` on a failed controller.
            for bio in core::mem::take(bios) {
                bio.complete(Err(BioError::Io));
            }
            return;
        }
        let mut io = ctrl.queues[qi].lock(s);
        if io.recovery != Recovery::None {
            // Resubmitted when the reset enables the queue.
            return;
        }
        let mut started = 0u64;
        let mut refused = Vec::new();
        for mut bio in core::mem::take(bios) {
            if !refused.is_empty() {
                refused.push(bio);
                continue;
            }
            let Some(&cid) = io.free.last() else {
                refused.push(bio);
                continue;
            };
            // Before `map` takes the buffer.
            let blocks = (bio.len() >> self.shift) as u32;
            let Ok(data) = ctrl.map(&mut bio) else {
                refused.push(bio);
                continue;
            };
            let segs: &[vm::dma::Segment] = match &data {
                Data::None => &[],
                Data::Read(d) => d.segments(),
                Data::Write(d) => d.segments(),
            };
            if !prp_shaped(segs, PRP_LIST / 8) {
                bio.buf = data.unmap();
                bio.complete(Err(BioError::Invalid));
                continue;
            }
            let (prp1, prp2) = prp_pair(segs, &io.prps, usize::from(cid) * (PRP_LIST / 8));
            let lba = bio.offset >> self.shift;
            let opcode = match bio.op {
                BioOp::Read => IO_READ,
                BioOp::Write => IO_WRITE,
                BioOp::Flush => IO_FLUSH,
            };
            let c = Command {
                opcode,
                nsid: self.nsid,
                prp1,
                prp2,
                cdw10: lba as u32,
                cdw11: (lba >> 32) as u32,
                cdw12: blocks.saturating_sub(1),
                ..Command::default()
            };
            io.free.pop();
            io.rings.push(&c, cid);
            io.slots[usize::from(cid)] = Some(InFlight {
                req: Req::Bio(bio),
                data,
                cmd: c,
                retries: 0,
                deadline: Deadline::Unset,
            });
            started += 1;
        }
        let mut wake = false;
        if started > 0 {
            QueueStats::add(&ctrl.knobs.stats[qi].cmds, started);
            ctrl.regs.sq_doorbell(io.id, io.rings.tail);
            wake = ctrl.arm();
        }
        drop(io);
        if wake {
            ctrl.watch.queue.wake_all();
        }
        *bios = refused;
    }
}

/// The admin queue: polled, one command at a time.
struct Admin {
    rings: Rings,
    next_cid: u16,
}

/// Sleeps `ms` milliseconds.
fn sleep_ms(s: &Sleepable, ms: u64) {
    bus::manager().sleep_ms(s, ms);
}

impl Admin {
    /// Runs `c` and waits for its completion, at most `timeout_ms`: dword
    /// 0, or the status ([`ADMIN_FAILED`] if it never completed or the
    /// controller is gone).
    fn run(
        &mut self,
        regs: &Regs,
        s: &Sleepable,
        c: &Command,
        timeout_ms: u64,
    ) -> Result<u32, Status> {
        // Under INTx the admin completion would hold the input the I/O
        // queue shares until it is polled: masked until then.
        regs.mask();
        let r = self.poll(regs, s, c, timeout_ms);
        regs.unmask();
        r
    }

    fn poll(
        &mut self,
        regs: &Regs,
        s: &Sleepable,
        c: &Command,
        timeout_ms: u64,
    ) -> Result<u32, Status> {
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1);
        self.rings.push(c, cid);
        regs.sq_doorbell(0, self.rings.tail);
        for _ in 0..timeout_ms.max(1) {
            if let Some(cpl) = self.rings.pop() {
                regs.cq_doorbell(0, self.rings.head);
                if cpl.cid != cid {
                    continue;
                }
                return if cpl.status == 0 {
                    Ok(cpl.dw0)
                } else {
                    Err(cpl.status)
                };
            }
            if regs.csts() == GONE {
                break;
            }
            sleep_ms(s, 1);
        }
        Err(ADMIN_FAILED)
    }
}

/// Turns off a controller before the memory its queues are in goes back:
/// after an attach that failed once it was enabled, and at stop. It is
/// disabled, waited for, and its bus mastering turned off, so that it
/// cannot read or write that memory afterwards whatever state it is in.
/// (FreeBSD's `nvme_ctrlr_disable` waits for a controller that is still
/// becoming ready before it clears the enable; this clears it at once,
/// because the caller may be here for a controller that reports a fatal
/// status and never becomes ready, and bus mastering off covers the
/// rest.)
fn give_up(regs: &Regs, child: &PciChild, s: &Sleepable, timeout_ms: u64) {
    regs.mmio.write32(reg::INTMS, u32::MAX);
    regs.mmio.write32(reg::CC, 0);
    for _ in 0..timeout_ms.max(1) {
        let csts = regs.csts();
        if csts == GONE || csts & CSTS_RDY == 0 {
            break;
        }
        sleep_ms(s, 1);
    }
    child.set_bus_master(false);
    fault::record_gave_up(regs.mmio.read32(reg::CC), child.read16(4));
}

/// Waits until `CSTS.RDY` is `ready`, for at most CAP.TO (attach).
fn wait_ready(regs: &Regs, s: &Sleepable, ready: bool, timeout_ms: u64) -> Result<(), AttachError> {
    for _ in 0..timeout_ms.max(1) {
        let csts = regs.csts();
        if csts == GONE {
            return Err(AttachError::Device("controller gone"));
        }
        if csts & CSTS_CFS != 0 {
            return Err(AttachError::Device("controller fatal status"));
        }
        if (csts & CSTS_RDY != 0) == ready {
            return Ok(());
        }
        sleep_ms(s, 1);
    }
    Err(AttachError::Device("controller ready timeout"))
}

/// An identify field as CAM shows it (`cam_strvis_flag` with
/// `CAM_STRVIS_FLAG_NONASCII_SPC`): leading spaces and trailing spaces
/// and NULs trimmed, anything not printable ASCII a space.
fn strvis(b: &[u8]) -> String {
    let start = b.iter().position(|&c| c != b' ').unwrap_or(b.len());
    let end = b
        .iter()
        .rposition(|&c| c != b' ' && c != 0)
        .map_or(start, |i| i + 1)
        .max(start);
    b[start..end]
        .iter()
        .map(|&c| {
            if (0x20..0x80).contains(&c) {
                char::from(c)
            } else {
                ' '
            }
        })
        .collect()
}

/// A namespace's `GEOM::lunid` (`nvme_xpt`'s device id, as `xpt_getattr`
/// prints it): its NGUID in hex if it has one, else its EUI-64.
fn lunid(nguid: &[u8], eui64: &[u8]) -> Option<String> {
    use core::fmt::Write;
    let id = [nguid, eui64]
        .into_iter()
        .find(|b| b.iter().any(|&c| c != 0))?;
    let mut s = String::new();
    for b in id {
        let _ = write!(s, "{b:02x}");
    }
    Some(s)
}

/// An ASCII identify field, without its padding (spaces, or NULs).
fn ascii(b: &[u8]) -> String {
    String::from_utf8_lossy(b)
        .trim_matches(|c: char| c == '\0' || c.is_whitespace())
        .into()
}

/// An `nvmeN` instance.
pub struct Nvme {
    ctrl: Arc<Controller>,
    unit: u32,
    namespaces: Vec<Namespace>,
    lines: SpinLock<Vec<IrqLine>>,
    /// MSI-X vector count handed out (0: INTx).
    msix: usize,
    /// The MSI-X vectors, given back when the instance goes.
    _messages: Option<pci::bus::Messages>,
    identity: String,
    /// The model and serial number, as `nda` shows them (`descr`,
    /// `ident`).
    model: String,
    serial: String,
    watchdog: SpinLock<Option<Arc<Thread>>>,
    /// Its PCI function, for CAM's path inquiries.
    pci: Arc<PciChild>,
}

impl core::fmt::Debug for Nvme {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Nvme")
            .field("ctrl", &self.ctrl)
            .finish_non_exhaustive()
    }
}

fn filter(_: &Nvme, _: usize, _: &IrqCx) -> Filter {
    Filter::Schedule
}

fn completions(d: &Nvme, vector: usize, s: &Sleepable) {
    let ctrl = &d.ctrl;
    if fault::ignoring(ctrl.unit) {
        return;
    }
    // `nvme_ctrlr_shared_handler`: under INTx, masked while reaping.
    ctrl.regs.mask();
    for q in 0..ctrl.queues.len() {
        if ctrl.vectors[q] != vector {
            continue;
        }
        let r = ctrl.reap(s, q, true);
        ctrl.deliver(r);
        ctrl.resume(s, q);
    }
    ctrl.regs.unmask();
}

/// The watchdog thread: every half second while commands are
/// outstanding, [`Controller::timeout`]; asleep otherwise.
fn watchdog(ctrl: &Controller, s: &Sleepable) {
    let w = &ctrl.watch;
    // Acquire: pairs with stop's release.
    let stopping = || w.stopping.load(Ordering::Acquire);
    loop {
        w.queue
            .wait_until(s, || w.armed.load(Ordering::Relaxed) || stopping());
        if stopping() {
            return;
        }
        let mut stop = stopping;
        bus::manager().wait_timeout(s, &w.queue, &mut stop, timeout::CHECK_NS);
        if stopping() {
            return;
        }
        ctrl.timeout(s);
    }
}

impl Nvme {
    /// `nvme_sysctl_initialize_ctrlr`: the timeouts, and the queues'
    /// counters, summed and each.
    fn add_sysctls(&self, s: &Sleepable) {
        type Stat = fn(&QueueStats) -> &AtomicU64;
        const STATS: [(&str, &str, Stat); 6] = [
            ("num_cmds", "Number of commands submitted", |q| &q.cmds),
            (
                "num_intr_handler_calls",
                "Number of times interrupt handler was invoked (will typically be less than number of actual interrupts generated due to coalescing)",
                |q| &q.intr_handler_calls,
            ),
            ("num_retries", "Number of commands retried", |q| &q.retries),
            (
                "num_failures",
                "Number of commands ending in failure after all retries",
                |q| &q.failures,
            ),
            (
                "num_ignored",
                "Number of interrupts posted, but were administratively ignored",
                |q| &q.ignored,
            ),
            (
                "num_recovery_nolock",
                "Number of times that we failed to lock recovery in the ISR",
                |q| &q.recovery_nolock,
            ),
        ];
        let read = |a: &AtomicU64| a.load(Ordering::Relaxed).cast_signed();
        let unit = self.unit;
        bus::manager().sysctl(s, &mut |t| {
            let Some(node) = bus::device_node(t, Nvme::NAME, unit) else {
                return;
            };
            let n = self.ctrl.queues.len() as u32;
            let _ = t.add_value(
                node,
                Number::Auto,
                "num_io_queues",
                "Number of I/O queue pairs",
                Value::Uint(Box::new(move || n)),
            );
            for (name, descr, admin) in [
                (
                    "admin_timeout_period",
                    "Timeout period for Admin queue (in seconds)",
                    true,
                ),
                (
                    "timeout_period",
                    "Timeout period for I/O queues (in seconds)",
                    false,
                ),
            ] {
                let (r, w) = (Arc::clone(&self.ctrl.knobs), Arc::clone(&self.ctrl.knobs));
                let _ = t.add_writable(
                    node,
                    Number::Auto,
                    name,
                    descr,
                    ctlflag::MPSAFE,
                    // Relaxed: a setting, read when a command is next
                    // stamped.
                    Value::Uint(Box::new(move || r.period(admin).load(Ordering::Relaxed))),
                    sysctl::int_writer(move |v| {
                        let p = timeout::check_period(v).ok_or(Errno::EINVAL)?;
                        w.period(admin).store(p, Ordering::Relaxed);
                        Ok(())
                    }),
                );
            }
            for (name, descr, field) in STATS {
                let c = Arc::clone(&self.ctrl.knobs);
                let _ = t.add_formatted(
                    node,
                    Number::Auto,
                    name,
                    descr,
                    ctltype::S64,
                    "IU",
                    Value::S64(Box::new(move || {
                        c.stats.iter().map(|q| read(field(q))).sum()
                    })),
                );
            }
            let Ok(ioq) = t.add_node(node, Number::Auto, "ioq", "I/O Queues") else {
                return;
            };
            for i in 0..self.ctrl.queues.len() {
                let Ok(qn) = t.add_node(ioq, Number::Auto, &format!("{i}"), "IO Queue") else {
                    continue;
                };
                let entries = self.ctrl.knobs.stats[i].entries;
                let _ = t.add_value(
                    qn,
                    Number::Auto,
                    "num_entries",
                    "Number of entries in hardware queue",
                    Value::Uint(Box::new(move || entries)),
                );
                let _ = t.add_value(
                    qn,
                    Number::Auto,
                    "num_trackers",
                    "Number of trackers pre-allocated for this queue pair",
                    Value::Uint(Box::new(move || entries - 1)),
                );
                for (name, descr, field) in STATS {
                    let c = Arc::clone(&self.ctrl.knobs);
                    let _ = t.add_value(
                        qn,
                        Number::Auto,
                        name,
                        descr,
                        Value::S64(Box::new(move || read(field(&c.stats[i])))),
                    );
                }
                let c = Arc::clone(&self.ctrl.knobs);
                let _ = t.add_value(
                    qn,
                    Number::Auto,
                    "recovery",
                    "Current recovery state of the queue",
                    Value::Uint(Box::new(move || {
                        c.stats[i].recovery.load(Ordering::Relaxed)
                    })),
                );
            }
        });
    }
}

impl Driver for Nvme {
    const NAME: &'static str = "nvme";
    // FreeBSD probes a generic NVMe controller at BUS_PROBE_GENERIC.
    const IDS: Ids = Ids::Pci(&[PciId::class(0x01_08_02)]);
    const CONCURRENCY: bus::Concurrency = bus::Concurrency::Concurrent;

    fn describe(ident: &Ident) -> String {
        if let Ident::Pci(i, _, _) = ident
            && let Some((_, _, d)) = KNOWN
                .iter()
                .find(|(v, dev, _)| *v == i.vendor && *dev == i.device)
        {
            return (*d).into();
        }
        "Generic NVMe Device".into()
    }

    fn attach(cx: &mut AttachCx<'_>) -> Result<Self, AttachError> {
        let child = cx.bus_data_arc::<PciChild>().ok_or(AttachError::Decline)?;
        let s = cx.sleepable();
        let mmio = cx.mmio_bytes(0)?;
        child.enable_memory();
        child.set_bus_master(true);
        // Attach holds the INTx mask until it is done.
        let mut regs = Regs {
            mmio,
            stride: 4,
            intx: false,
            masks: SpinLock::new(1),
        };
        // An exit before the controller is ours leaves it unable to
        // master the bus, in whatever state the firmware left it.
        let refuse = |why: &'static str| {
            child.set_bus_master(false);
            AttachError::Device(why)
        };
        let cap = regs.read64(reg::CAP);
        if cap == u64::MAX {
            return Err(refuse("registers read all ones"));
        }
        regs.stride = 4 << ((cap >> 32) & 0xf);
        let mqes = (cap & 0xffff) as u16;
        let timeout_ms = ((cap >> 24) & 0xff).max(1) * 500;
        if (cap >> 37) & 1 == 0 {
            return Err(refuse("no NVM command set"));
        }
        if (cap >> 48) & 0xf != 0 {
            return Err(refuse("4 KiB pages not supported"));
        }
        let version = regs.mmio.read32(reg::VS);
        let (io_period, admin_period) = timeout::periods();
        let admin_ms = u64::from(admin_period) * 1000;

        // Reset, then the admin queue.
        regs.mmio.write32(reg::CC, 0);
        wait_ready(&regs, s, false, timeout_ms).inspect_err(|_| child.set_bus_master(false))?;
        // Queues and PRP lists: contiguous memory. Data: PRP-shaped
        // segments, each within one page, dword-aligned.
        let rings_tag = cx
            .dma_tag(DmaConstraints::UNLIMITED)
            .inspect_err(|_| child.set_bus_master(false))?;
        let tag = cx
            .dma_tag(DmaConstraints {
                addr_bits: 64,
                align: 4,
                boundary: Some(PAGE as u64),
                max_segment: PAGE as u64,
                ..DmaConstraints::UNLIMITED
            })
            .inspect_err(|_| child.set_bus_master(false))?;
        let admin_entries = ADMIN_ENTRIES.min(mqes.saturating_add(1));
        let rings =
            Rings::new(&rings_tag, admin_entries).inspect_err(|_| child.set_bus_master(false))?;
        regs.set_admin(&rings);
        // Interrupts stay masked while admin commands are polled.
        regs.mmio.write32(reg::INTMS, u32::MAX);
        regs.mmio.write32(reg::CC, CC_EN | CC_ENTRIES);
        // From here the controller has the addresses of memory that is
        // freed when this returns an error: every such return turns the
        // controller off first (`failed` runs before the locals drop).
        let failed = |regs: &Regs, e: AttachError| {
            give_up(regs, &child, s, timeout_ms);
            e
        };
        wait_ready(&regs, s, true, timeout_ms).map_err(|e| failed(&regs, e))?;
        if fault::take_fail_attach() {
            return Err(failed(
                &regs,
                AttachError::Device("injected attach failure"),
            ));
        }
        let mut admin = Admin { rings, next_cid: 0 };

        let identify = tag
            .coherent::<u8>(PAGE)
            .map_err(|_| failed(&regs, AttachError::NoMemory))?;
        let id_cmd = |cns: u32, nsid: u32| Command {
            opcode: ADMIN_IDENTIFY,
            nsid,
            prp1: identify.bus_addr(),
            cdw10: cns,
            ..Command::default()
        };
        if admin
            .run(&regs, s, &id_cmd(CNS_CONTROLLER, 0), admin_ms)
            .is_err()
        {
            return Err(failed(
                &regs,
                AttachError::Device("identify controller failed"),
            ));
        }
        let bytes = |a: usize, b: usize| (a..b).map(|i| identify.read(i)).collect::<Vec<u8>>();
        let page = || {
            let mut b = Box::new([0u8; 4096]);
            for (i, v) in b.iter_mut().enumerate() {
                *v = identify.read(i);
            }
            b
        };
        let cdata = page();
        let model = ascii(&bytes(24, 64));
        let serial = ascii(&bytes(4, 24));
        // As `nda` shows them; read now, before the namespaces' identify
        // data replaces the controller's in the buffer.
        let (nda_model, nda_serial) = (strvis(&bytes(24, 64)), strvis(&bytes(4, 24)));
        let firmware = ascii(&bytes(64, 72));
        let mdts = identify.read(77);
        let max_transfer = if mdts == 0 {
            MAX_TRANSFER
        } else {
            MAX_TRANSFER.min(PAGE << mdts)
        };

        // I/O queues: one pair per CPU, within what the controller grants
        // and the MSI-X vectors allow (vector 0 is shared with admin).
        let cpus = sched::online_cpus().max(1);
        let want = u16::try_from(cpus).unwrap_or(u16::MAX);
        // One pair more is asked for, for a dump (docs/DUMP.md §5): the I/O queues below are
        // what they would be without it, since `granted.min(cpus)` is the same either way.
        let ask = want.saturating_add(1);
        let granted = admin
            .run(
                &regs,
                s,
                &Command {
                    opcode: ADMIN_SET_FEATURES,
                    cdw10: FEATURE_QUEUES,
                    cdw11: u32::from(ask - 1) << 16 | u32::from(ask - 1),
                    ..Command::default()
                },
                admin_ms,
            )
            .map_or(1, |dw0| ((dw0 & 0xffff).min(dw0 >> 16) + 1) as usize);
        let (mut lines, messages) = match pci::bus::msix_lines(cx, granted.min(cpus) as u16) {
            Ok((l, m)) => (l, Some(m)),
            Err(_) => (Vec::new(), None),
        };
        let msix = lines.len();
        regs.intx = msix == 0;
        if lines.is_empty() {
            lines.push(cx.irq(0).map_err(|e| failed(&regs, e.into()))?);
        }
        let nqueues = granted.min(cpus).min(lines.len()).max(1);
        let spare = if granted > nqueues {
            (nqueues + 1) as u16
        } else {
            0
        };
        bus::manager().log(format_args!(
            "nvme{}: {nqueues} I/O queue pairs ({granted} granted of {ask} asked for, {} MSI-X \
             vectors), {}",
            cx.unit(),
            msix,
            if spare == 0 {
                "no spare pair for dumps"
            } else {
                "a spare pair for dumps"
            }
        ));
        let entries = IO_ENTRIES.min(mqes.saturating_add(1));
        let mut queues = Vec::new();
        let mut stats = Vec::new();
        let mut vectors = Vec::new();
        for i in 0..nqueues {
            let qid = (i + 1) as u16;
            let vector = if msix > 0 { i % msix } else { 0 };
            let rings = Rings::new(&rings_tag, entries).map_err(|e| failed(&regs, e))?;
            let size = u32::from(entries) - 1;
            let (cq, sq) =
                queue_commands(qid, vector, size, rings.cq.bus_addr(), rings.sq.bus_addr());
            if admin.run(&regs, s, &cq, admin_ms).is_err()
                || admin.run(&regs, s, &sq, admin_ms).is_err()
            {
                return Err(failed(
                    &regs,
                    AttachError::Device("I/O queue creation failed"),
                ));
            }
            let prps = rings_tag
                .coherent::<u64>(usize::from(entries) * (PRP_LIST / 8))
                .map_err(|_| failed(&regs, AttachError::NoMemory))?;
            queues.push(Mutex::new(
                &QUEUE_LOCK,
                IoQueue {
                    id: qid,
                    rings,
                    prps,
                    slots: (0..entries).map(|_| None).collect(),
                    // One command ID short of full keeps the ring from
                    // overflowing.
                    free: (0..entries - 1).rev().collect(),
                    recovery: Recovery::None,
                },
            ));
            stats.push(QueueStats::new(entries));
            vectors.push(vector);
        }

        // Namespaces: the active list, else 1..=NN.
        let nn = u32::from_le_bytes([
            identify.read(516),
            identify.read(517),
            identify.read(518),
            identify.read(519),
        ]);
        let mut nsids: Vec<u32> = Vec::new();
        if admin
            .run(&regs, s, &id_cmd(CNS_ACTIVE_NAMESPACES, 0), admin_ms)
            .is_ok()
        {
            for i in 0..1024 {
                let id = identify.read_at::<u32>(4 * i);
                if id == 0 {
                    break;
                }
                nsids.push(id);
            }
        } else {
            nsids.extend(1..=nn.min(1024));
        }
        let mut namespaces = Vec::new();
        for nsid in nsids {
            if admin
                .run(&regs, s, &id_cmd(CNS_NAMESPACE, nsid), admin_ms)
                .is_err()
            {
                continue;
            }
            let blocks = identify.read_at::<u64>(0);
            let flbas = identify.read(26);
            let format = usize::from(flbas & 0xf | (flbas >> 5 & 0x3) << 4);
            let shift = u32::from(identify.read(128 + 4 * format + 2));
            if blocks == 0 || !(9..=16).contains(&shift) {
                continue;
            }
            let field = |a: usize, b: usize| (a..b).map(|i| identify.read(i)).collect::<Vec<u8>>();
            namespaces.push(Namespace {
                nsid,
                shift,
                blocks,
                lunid: lunid(&field(104, 120), &field(120, 128)),
                nsdata: page(),
            });
        }
        let admin_prp = rings_tag
            .coherent::<u64>(PRP_LIST / 8)
            .map_err(|_| failed(&regs, AttachError::NoMemory))?;
        // Unmask (INTx and MSI; MSI-X ignores the masks).
        *regs.masks.lock() -= 1;
        regs.unmask_unheld();
        let unit = cx.unit();
        Ok(Self {
            model: nda_model,
            serial: nda_serial,
            identity: alloc::format!(
                "{model} (serial {serial}, firmware {firmware}, NVMe {}.{})",
                version >> 16,
                version >> 8 & 0xff
            ),
            ctrl: Arc::new(Controller {
                regs,
                tag,
                rings_tag,
                unit,
                node: cx.node(),
                queues,
                spare: AtomicU16::new(spare),
                dump: SpinLock::new(None),
                knobs: Arc::new(Knobs {
                    stats,
                    timeout_period: AtomicU32::new(io_period),
                    admin_timeout_period: AtomicU32::new(admin_period),
                }),
                vectors,
                max_transfer,
                disks: SpinLock::new(Vec::new()),
                admin: Mutex::new(&ADMIN_LOCK, admin),
                identify,
                cdata,
                vs: version,
                admin_prp,
                cam_devices: SpinLock::new(Vec::new()),
                cam_bus: SpinLock::new(None),
                nodes: SpinLock::new(Vec::new()),
                stopped: Mutex::new(&CONFIG_LOCK, false),
                ready_timeout_ms: timeout_ms,
                failed: AtomicBool::new(false),
                isr_warned: AtomicBool::new(false),
                watch: Watch {
                    queue: WaitQueue::new(),
                    armed: AtomicBool::new(false),
                    stopping: AtomicBool::new(false),
                },
            }),
            unit,
            namespaces,
            lines: SpinLock::new(lines),
            msix,
            _messages: messages,
            watchdog: SpinLock::new(None),
            pci: child,
        })
    }

    fn start(&self, cx: &mut StartCx<'_, Self>) -> Result<(), AttachError> {
        let lines = core::mem::take(&mut *self.lines.lock());
        // With a vector for each I/O queue, queue `q`'s is bound to CPU
        // `q`, the CPU whose requests the queue takes (`bus_bind_intr` to
        // `qpair->cpu` in `nvme_ctrlr_construct_io_qpairs`): a completion
        // arrives where the thread that waits for it last ran.
        let per_cpu = self.msix > 0 && lines.len() == self.ctrl.queues.len();
        for (v, line) in lines.into_iter().enumerate() {
            let cpu = (per_cpu && v < sched::online_cpus())
                .then(|| u32::try_from(v).ok().map(hal::CpuId))
                .flatten();
            cx.interrupt_on(line, Some(filter), Some(completions), v, cpu)?;
        }
        let ctrl = Arc::clone(&self.ctrl);
        let t = sched::Builder::new("nvme watchdog")
            .priority(sched::Priority::KERNEL)
            .spawn(move |s| watchdog(&ctrl, s))
            .map_err(|_| AttachError::NoMemory)?;
        *self.watchdog.lock() = Some(t);
        bus::manager().log(format_args!(
            "nvme{}: {}, {} I/O queue(s) on {}",
            self.unit,
            self.identity,
            self.ctrl.queues.len(),
            if self.msix > 0 { "MSI-X" } else { "INTx" }
        ));
        self.add_sysctls(cx.sleepable());
        // The controller's node (`nvme_ctrlr_construct`).
        let name = self.ctrl.name();
        let ctrl_dev = Arc::new(user::CtrlDev {
            ctrl: Arc::downgrade(&self.ctrl),
        });
        let _ = vfs::devices::make_dev(name.as_bytes(), 0o600, 0, 0, ctrl_dev);
        self.ctrl.nodes.lock().push(name);
        // The namespaces and the CAM bus come from the configuration hook
        // (`nvme_ctrlr_start_config_hook`), once the boot has attached
        // what it found: CAM numbers the bus after those that attach
        // registered, as FreeBSD's. It holds the controller weakly; one
        // stopped first configures nothing.
        let ctrl = Arc::downgrade(&self.ctrl);
        let pci = Arc::clone(&self.pci);
        let namespaces = self.namespaces.clone();
        let names = (self.model.clone(), self.serial.clone());
        bus::config_intrhook_oneshot(cx.sleepable(), &format!("nvme{}", self.unit), move |s| {
            if let Some(ctrl) = ctrl.upgrade() {
                configure(&ctrl, &pci, &namespaces, &names, s);
            }
        });
        Ok(())
    }

    fn stop(&self, cx: &mut StopCx<'_>, _: StopReason) {
        let s = cx.sleepable();
        // The watchdog first: no reset may race the shutdown.
        let w = &self.ctrl.watch;
        // Release: pairs with the watchdog's acquire.
        w.stopping.store(true, Ordering::Release);
        w.queue.wake_all();
        let t = self.watchdog.lock().take();
        if let Some(t) = t {
            t.join(s);
        }
        // A configuration hook still to run finds it stopped.
        let mut stopped = self.ctrl.stopped.lock(s);
        *stopped = true;
        drop(stopped);
        // What userland reaches it by goes first: CAM's devices and bus,
        // and the device nodes. Each taken in its own statement: no
        // spinlock held while they go.
        let devices = core::mem::take(&mut *self.ctrl.cam_devices.lock());
        for d in devices {
            d.remove(s);
        }
        let bus = self.ctrl.cam_bus.lock().take();
        if let Some(b) = bus {
            b.deregister(s);
        }
        let nodes = core::mem::take(&mut *self.ctrl.nodes.lock());
        for n in nodes {
            vfs::devices::destroy_dev(s, n.as_bytes());
        }
        let disks = core::mem::take(&mut *self.ctrl.disks.lock());
        for disk in disks {
            storage::withdraw(s, &disk);
        }
        // Withdrawing stops new I/O; commands already sent finish first
        // (the handlers are still installed), for at most a second.
        let in_flight = || {
            self.ctrl
                .queues
                .iter()
                .map(|q| q.lock(s).slots.iter().filter(|f| f.is_some()).count())
                .sum::<usize>()
        };
        for _ in 0..1000 {
            if in_flight() == 0 {
                break;
            }
            sleep_ms(s, 1);
        }
        let regs = &self.ctrl.regs;
        // A normal shutdown, then disabled: no more DMA.
        let cc = regs.mmio.read32(reg::CC);
        regs.mmio.write32(reg::CC, cc | CC_SHN_NORMAL);
        for _ in 0..1000 {
            if regs.csts() & (3 << 2) == CSTS_SHST_DONE {
                break;
            }
            sleep_ms(s, 1);
        }
        // Masked first: the controller must not leave its INTx input
        // asserted once our handler is gone.
        // Disabled, waited for, and unable to master the bus before the
        // queues' memory goes back with the instance (`give_up`).
        give_up(regs, &self.pci, s, 1000);
        let gone = status::make(0, status::SC_ABORTED_BY_REQUEST, true);
        for q in &self.ctrl.queues {
            let mut r = Reaped::default();
            let (sqid, held): (u16, Vec<(usize, InFlight)>) = {
                let mut io = q.lock(s);
                let held = io
                    .slots
                    .iter_mut()
                    .enumerate()
                    .filter_map(|(i, f)| f.take().map(|f| (i, f)))
                    .collect();
                (io.id, held)
            };
            for (i, f) in held {
                f.end(&mut r, Err(BioError::Gone), gone, 0, sqid, i as u16);
            }
            for (bio, res) in r.done {
                bio.complete(res);
            }
            for (w, d) in r.passed {
                w.finish(d);
            }
        }
    }
}

/// The configuration hook's work (`nvme_ctrlr_start_config_hook` through
/// `nvme_sim_new_controller` and `nvme_ns_construct`): the CAM bus, which
/// keeps a wildcard path; each namespace's `nda` disk, its CAM device and
/// pass device, and its nodes `nvmeNnM` and `nvmeNnsM`.
/// `names` are the model and serial number as `nda` shows them.
fn configure(
    ctrl: &Arc<Controller>,
    pci: &Arc<PciChild>,
    namespaces: &[Namespace],
    names: &(String, String),
    s: &Sleepable,
) {
    let stopped = ctrl.stopped.lock(s);
    if *stopped || ctrl.failed.load(Ordering::Acquire) {
        return;
    }
    let name = ctrl.name();
    let sim = Arc::new(user::NvmeSim {
        ctrl: Arc::downgrade(ctrl),
        pci: Arc::clone(pci),
        unit: ctrl.unit,
        vs: ctrl.vs,
        nn: u32::from_le_bytes([
            ctrl.cdata[516],
            ctrl.cdata[517],
            ctrl.cdata[518],
            ctrl.cdata[519],
        ]),
        maxio: u32::try_from(ctrl.max_transfer).unwrap_or(u32::MAX),
    });
    let bus = cam::Bus::register(
        cam::SimName {
            name: "nvme",
            unit: ctrl.unit,
            bus_id: 0,
        },
        sim,
        true,
    );
    let mut disks = Vec::new();
    for ns in namespaces {
        let block = 1u32 << ns.shift;
        let info = DiskInfo {
            name: "nda",
            unit: storage::alloc_unit("nda"),
            sector_size: block,
            sectors: ns.blocks,
            max_transfer: ctrl.max_transfer,
            read_only: false,
        };
        let queues = NsQueues {
            ctrl: Arc::clone(ctrl),
            nsid: ns.nsid,
            shift: ns.shift,
        };
        // `nda` on CAM's bus, with its pass device.
        user::announce(ctrl, info.unit, bus.path_id(), ns.nsid);
        let disk = storage::publish(s, info, Arc::new(queues));
        // What `nda` gives GEOM (`ndaregister`): the model and serial
        // number, a solid-state disk, and CAM's devstat entry.
        disk.describe(storage::Description {
            descr: names.0.clone(),
            ident: names.1.clone(),
            lunid: ns.lunid.clone(),
            rotation: storage::Rotation::NonRotating,
            ..storage::Description::default()
        });
        disk.set_devstat(storage::devstat::Kind::NVME);
        let dev = bus.add_device(user::cam_device(ctrl, ns.nsid, &ns.nsdata, info.unit));
        ctrl.cam_devices.lock().push(dev);
        let node = format!("{name}n{}", ns.nsid);
        let alias = format!("{name}ns{}", ns.nsid);
        let ns_dev = Arc::new(user::NsDev {
            ctrl: Arc::downgrade(ctrl),
            disk: Arc::clone(&disk),
            nsid: ns.nsid,
        });
        let _ = vfs::devices::make_dev(node.as_bytes(), 0o600, 0, 0, ns_dev);
        let _ = vfs::devices::make_dev_alias(alias.as_bytes(), node.as_bytes());
        ctrl.nodes.lock().extend([alias, node]);
        disks.push(disk);
    }
    *ctrl.disks.lock() = disks;
    *ctrl.cam_bus.lock() = Some(bus);
    drop(stopped);
}

/// The declaration for the build's driver table.
pub const DRIVER: DriverDecl = DriverDecl::of::<Nvme>();
