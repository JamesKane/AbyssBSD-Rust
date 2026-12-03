// SPDX-License-Identifier: BSD-2-Clause
//! Message-signalled interrupts: MSI and MSI-X as an interrupt domain
//! (docs/DRIVER-MODEL.md §8.3).
//!
//! One domain, [`PCI_MSI`], serves every function. Its inputs index a
//! table of message sources: an MSI-X table entry, or a function's MSI
//! capability (one message). Connecting an input asks the platform's
//! [`MsiPlatform`] for a message (on amd64, a LAPIC vector at the target
//! CPU) and writes it into the source, masked. Enabling MSI or MSI-X on a
//! function is the bus's job ([`enable_msix`], [`enable_msi`]): drivers
//! get interrupt lines, never the capability.
//!
//! A message is a memory write by the function, so under an IOMMU it goes
//! through the function's context like its DMA (docs/IOMMU.md §4.8).
//! Enabling messages for a translated context maps the platform's
//! doorbell page into its domain once ([`MsiPlatform::doorbell`],
//! FreeBSD's `MSI_IOMMU_INIT` and `iommu_map_msi`); connecting an input
//! composes the message as ever and then moves its address into that
//! mapping (`intr_map_msi`'s `iommu_translate_msi`). This layer sees only
//! the domain (`vm::dma::IoDomain`), never the unit behind it.
//!
//! Behavior reference: sys/kern/subr_intr.c (`intr_alloc_msix`,
//! `intr_map_msi`), sys/arm64/arm64/gicv3_its.c (`gicv3_iommu_init`),
//! sys/dev/iommu/iommu_gas.c (`iommu_map_msi`, `iommu_translate_msi`).

use alloc::sync::Arc;
use alloc::vec::Vec;

use bus::iommu::Context;
use devtree::strings::PciAddress;
use hal::CpuId;
use irq::{IrqDomain, IrqError, Polarity, Trigger};
use sync::{Once, SpinLock};
use vm::dma::IoDomain;

use crate::bus::PciChild;
use crate::caps::{self, Capability};
use crate::config::ConfigSpace;
use crate::header::{CMD_INTX_DISABLE, COMMAND};

/// What message-signalled interrupts need from the platform.
///
/// # Safety
/// The table writes of this module go to the address an implementation
/// returns, with no check: [`MsiPlatform::map`] must return only the
/// address of a live, writable mapping of the `len` bytes of device
/// memory at `pa` it was asked for, which stays mapped until
/// [`MsiPlatform::unmap`] is called for it.
pub unsafe trait MsiPlatform: Sync {
    /// A message from function `from` that interrupts `cpu`: (address,
    /// data, the root id dispatch will see), with the root allocated. (On
    /// arm64 the ITS translates by the sender, so the message depends on
    /// it.)
    fn compose(&self, from: PciAddress, cpu: CpuId) -> Option<(u64, u32, u32)>;
    /// Frees a root from [`MsiPlatform::compose`].
    fn release(&self, from: PciAddress, cpu: CpuId, root: u32);
    /// The physical address function `from`'s messages are written to,
    /// whose page a translating IOMMU must map (on arm64 the ITS's
    /// `GITS_TRANSLATER`). `None` when messages are not DMA an IOMMU
    /// translates: amd64's interrupt address range, which DMAR and AMD-Vi
    /// treat as interrupts.
    fn doorbell(&self, from: PciAddress) -> Option<u64>;
    /// Maps `len` bytes of device memory at `pa` uncached.
    fn map(&self, pa: u64, len: u64) -> Option<usize>;
    /// Unmaps a mapping from [`MsiPlatform::map`].
    fn unmap(&self, va: usize, len: u64);
}

static PLATFORM: Once<&'static dyn MsiPlatform> = Once::new();

/// Installs the platform's message composer. Without one (arm64 until
/// the ITS driver), functions use INTx.
pub fn set_platform(p: &'static dyn MsiPlatform) {
    let _ = PLATFORM.set(p);
}

/// Whether message-signalled interrupts are available.
#[must_use]
pub fn available() -> bool {
    PLATFORM.get().is_some()
}

/// One message source.
#[derive(Clone, Copy)]
enum Source {
    /// MSI-X table entry `entry`, whose table is mapped at `table`.
    MsiX {
        table: usize,
        /// The table mapping's length, unmapped with its last entry.
        table_len: u64,
        entry: u16,
        addr: PciAddress,
    },
    /// A function's MSI capability.
    Msi {
        cfg: &'static (dyn ConfigSpace + Sync),
        addr: PciAddress,
        cap: u8,
    },
}

/// One input of the domain: a message source, and the IOMMU domain its
/// messages go through, with the doorbell page mapped (`None`: physical
/// addresses). It holds the domain, so the doorbell's mapping lives as
/// long as a message can use it (docs/IOMMU.md §4.4).
#[derive(Clone)]
struct Input {
    source: Source,
    window: Option<Arc<dyn IoDomain>>,
}

/// The PCI MSI domain.
pub struct MsiDomain {
    sources: SpinLock<Vec<Option<Input>>>,
}

/// The one domain for every function's messages.
pub static PCI_MSI: MsiDomain = MsiDomain {
    sources: SpinLock::new(Vec::new()),
};

/// What keeps a mapped MSI-X table from being unmapped under a write to
/// it: every function that copies an input out of the domain's lock and
/// then writes its table entry does both inside one section, and
/// [`MsiDomain::remove`] waits for the sections that began before it took
/// the inputs out, then unmaps.
static TABLES: epoch::Epoch = epoch::Epoch::new("pci-msi");

impl core::fmt::Debug for MsiDomain {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MsiDomain").finish_non_exhaustive()
    }
}

/// MSI-X table entry layout: address low, address high, data, control.
const ENTRY: usize = 16;
/// Vector control: masked.
const ENTRY_MASKED: u32 = 1;

/// MSI-X message control: enable, function mask.
const MSIX_ENABLE: u16 = 1 << 15;
const MSIX_FUNCTION_MASK: u16 = 1 << 14;
/// MSI message control: enable, 64-bit address, per-vector masking.
const MSI_ENABLE: u16 = 1;
const MSI_64BIT: u16 = 1 << 7;
const MSI_MASKABLE: u16 = 1 << 8;

fn entry_ptr(table: usize, entry: u16, dword: usize) -> *mut u32 {
    core::ptr::with_exposed_provenance_mut(table + usize::from(entry) * ENTRY + dword * 4)
}

impl Source {
    /// The function sending the messages.
    fn function(self) -> PciAddress {
        match self {
            Self::MsiX { addr, .. } | Self::Msi { addr, .. } => addr,
        }
    }

    fn write_message(self, addr: u64, data: u32) {
        match self {
            Self::MsiX { table, entry, .. } => {
                // SAFETY: the table was mapped for its entries by
                // `enable_msix` (a live mapping, by the contract of
                // `MsiPlatform`), and the entry is ours. The caller got
                // this source from the domain inside a `TABLES` section
                // it is still in, and `MsiDomain::remove` unmaps a table
                // only after every such section has ended (or the caller
                // is `enable_msix`, before it gives the input to the
                // domain).
                unsafe {
                    entry_ptr(table, entry, 0).write_volatile(addr as u32);
                    entry_ptr(table, entry, 1).write_volatile((addr >> 32) as u32);
                    entry_ptr(table, entry, 2).write_volatile(data);
                }
            }
            Self::Msi { cfg, addr: a, cap } => {
                let at = u16::from(cap);
                let ctl = cfg.read16(a, at + 2);
                cfg.write32(a, at + 4, addr as u32);
                if ctl & MSI_64BIT != 0 {
                    cfg.write32(a, at + 8, (addr >> 32) as u32);
                    cfg.write16(a, at + 12, data as u16);
                } else {
                    cfg.write16(a, at + 8, data as u16);
                }
            }
        }
    }

    fn set_masked(self, masked: bool) {
        match self {
            Self::MsiX { table, entry, .. } => {
                let p = entry_ptr(table, entry, 3);
                // SAFETY: as in `write_message`.
                unsafe {
                    let v = p.read_volatile();
                    p.write_volatile(if masked {
                        v | ENTRY_MASKED
                    } else {
                        v & !ENTRY_MASKED
                    });
                }
            }
            Self::Msi { cfg, addr: a, cap } => {
                let at = u16::from(cap);
                let ctl = cfg.read16(a, at + 2);
                if ctl & MSI_MASKABLE != 0 {
                    let mask_at = at + if ctl & MSI_64BIT != 0 { 16 } else { 12 };
                    let v = cfg.read32(a, mask_at);
                    cfg.write32(a, mask_at, if masked { v | 1 } else { v & !1 });
                }
            }
        }
    }
}

impl MsiDomain {
    fn source(&self, hw: u32) -> Option<Source> {
        Some(self.sources.lock().get(hw as usize)?.as_ref()?.source)
    }

    fn input(&self, hw: u32) -> Option<Input> {
        self.sources.lock().get(hw as usize)?.clone()
    }

    /// The mapped MSI-X table input `hw`'s entry is in.
    #[cfg(test)]
    pub(crate) fn table_of(&self, hw: u32) -> Option<usize> {
        match self.source(hw)? {
            Source::MsiX { table, .. } => Some(table),
            Source::Msi { .. } => None,
        }
    }

    fn add(&self, s: Input) -> u32 {
        let mut v = self.sources.lock();
        let i = match v.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                v.push(None);
                v.len() - 1
            }
        };
        v[i] = Some(s);
        u32::try_from(i).unwrap_or(u32::MAX)
    }

    /// Forgets inputs (after their handlers are removed), unmapping an
    /// MSI-X table once its last entry goes.
    ///
    /// A mask, unmask, connect or disconnect of one of the inputs on
    /// another CPU that found it before this took it out finishes its
    /// table write first: the unmapping waits for it (`TABLES`). Call it
    /// from a thread, outside any interrupt handler.
    pub fn remove(&self, hws: &[u32]) {
        let mut v = self.sources.lock();
        let mut tables = Vec::new();
        for &h in hws {
            if let Some(slot) = v.get_mut(h as usize)
                && let Some(Input {
                    source:
                        Source::MsiX {
                            table, table_len, ..
                        },
                    ..
                }) = slot.take()
                && !tables.contains(&(table, table_len))
            {
                tables.push((table, table_len));
            }
        }
        let unused: Vec<(usize, u64)> = tables
            .into_iter()
            .filter(|&(t, _)| {
                !v.iter().any(|s| {
                    matches!(s, Some(Input { source: Source::MsiX { table, .. }, .. }) if *table == t)
                })
            })
            .collect();
        drop(v);
        if unused.is_empty() {
            return;
        }
        // Whoever copied one of these inputs out before the lock was
        // dropped is in a section that began before now. The wait is a
        // spin on sections other CPUs are in: `remove` is for thread
        // context with no spin lock held and preemption on (a detach).
        TABLES.synchronize(&mut || hal::spin_hint());
        if let Some(p) = PLATFORM.get() {
            for (va, len) in unused {
                p.unmap(va, len);
            }
        }
    }
}

impl IrqDomain for MsiDomain {
    fn name(&self) -> &'static str {
        "pci-msi"
    }

    fn pin_numbered(&self) -> bool {
        false
    }

    fn connect(&self, hw: u32, _: Trigger, _: Polarity, cpu: CpuId) -> Result<u32, IrqError> {
        let _table = TABLES.enter();
        let Input {
            source: src,
            window,
        } = self.input(hw).ok_or(IrqError::NoSuchInput)?;
        let p = PLATFORM.get().ok_or(IrqError::NoSuchInput)?;
        let (addr, data, root) = p.compose(src.function(), cpu).ok_or(IrqError::NoVector)?;
        // FreeBSD's `intr_map_msi`: the composed address, then
        // `iommu_translate_msi` into the doorbell's mapping, which
        // enabling made (so this only looks it up).
        let addr = match window.as_deref().map(|d| d.doorbell(addr)) {
            None => addr,
            Some(Ok(a)) => a,
            Some(Err(_)) => {
                p.release(src.function(), cpu, root);
                return Err(IrqError::NoVector);
            }
        };
        src.set_masked(true);
        src.write_message(addr, data);
        Ok(root)
    }

    fn disconnect(&self, hw: u32, cpu: CpuId, root: u32) {
        let _table = TABLES.enter();
        let Some(src) = self.source(hw) else {
            return;
        };
        src.set_masked(true);
        src.write_message(0, 0);
        if let Some(p) = PLATFORM.get() {
            p.release(src.function(), cpu, root);
        }
    }

    fn mask(&self, hw: u32) {
        let _table = TABLES.enter();
        if let Some(s) = self.source(hw) {
            s.set_masked(true);
        }
    }

    fn unmask(&self, hw: u32) {
        let _table = TABLES.enter();
        if let Some(s) = self.source(hw) {
            s.set_masked(false);
        }
    }
}

/// Why message-signalled interrupts could not be enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsiError {
    /// No platform composer (arm64 before the ITS).
    Unavailable,
    /// The function lacks the capability.
    NoCapability,
    /// The table's BAR is missing or too small.
    BadTable,
    /// The table could not be mapped.
    MapFailed,
    /// The function's IOMMU context could not be made, or the doorbell
    /// not mapped in its domain (FreeBSD's `MSI_IOMMU_INIT` failing).
    Iommu,
}

/// The domain a function's messages go through, its doorbell page mapped
/// there first (FreeBSD's `gicv3_iommu_init`): `None` for a function
/// without a context, a pass-through one, or a platform whose messages no
/// IOMMU translates.
fn window(
    p: &dyn MsiPlatform,
    from: PciAddress,
    ctx: Option<&Context>,
) -> Result<Option<Arc<dyn IoDomain>>, MsiError> {
    let Some(Context::Translated(d)) = ctx else {
        return Ok(None);
    };
    let Some(pa) = p.doorbell(from) else {
        return Ok(None);
    };
    d.doorbell(pa).map_err(|_| MsiError::Iommu)?;
    Ok(Some(Arc::clone(d)))
}

/// The MSI-X vectors a function supports, if it has the capability.
#[must_use]
pub fn msix_count(child: &PciChild) -> Option<u16> {
    let cap = caps::find(&child.function.caps, caps::id::MSIX)?;
    Some((child.read16(u16::from(cap.offset) + 2) & 0x7ff) + 1)
}

/// Enables MSI-X on `f` with `want` vectors (at most its table size),
/// every entry masked and INTx disabled. Returns the domain inputs, one per
/// vector, in table order. `ctx` is the function's IOMMU context, if it
/// has one: a translated one gets the doorbell mapped in its domain, and
/// the messages go there.
///
/// # Errors
///
/// Why messages could not be enabled; the function is left as it was.
pub fn enable_msix(
    child: &PciChild,
    want: u16,
    ctx: Option<&Context>,
) -> Result<Vec<u32>, MsiError> {
    let (cfg, f) = (child.cfg, &child.function);
    let p = *PLATFORM.get().ok_or(MsiError::Unavailable)?;
    let cap: Capability = caps::find(&f.caps, caps::id::MSIX).ok_or(MsiError::NoCapability)?;
    let a = f.addr;
    let at = u16::from(cap.offset);
    let ctl = cfg.read16(a, at + 2);
    let size = (ctl & 0x7ff) + 1;
    let n = want.min(size).max(1);
    let table = cfg.read32(a, at + 4);
    let (bir, offset) = ((table & 7) as u8, u64::from(table & !7));
    let bar = f
        .bars
        .iter()
        .find(|b| b.index == bir)
        .ok_or(MsiError::BadTable)?;
    let len = u64::from(n) * ENTRY as u64;
    if offset + len > bar.size {
        return Err(MsiError::BadTable);
    }
    let window = window(p, a, ctx)?;
    let va = p.map(bar.base + offset, len).ok_or(MsiError::MapFailed)?;
    // Function mask on while the entries are set up; INTx off.
    cfg.write16(a, at + 2, ctl | MSIX_ENABLE | MSIX_FUNCTION_MASK);
    let cmd = cfg.read16(a, COMMAND);
    cfg.write16(a, COMMAND, cmd | CMD_INTX_DISABLE);
    let hws = (0..n)
        .map(|entry| {
            let s = Source::MsiX {
                table: va,
                table_len: len,
                entry,
                addr: a,
            };
            s.set_masked(true);
            PCI_MSI.add(Input {
                source: s,
                window: window.clone(),
            })
        })
        .collect();
    cfg.write16(a, at + 2, (ctl | MSIX_ENABLE) & !MSIX_FUNCTION_MASK);
    Ok(hws)
}

/// Turns MSI-X off on `f` and INTx back on, once its vectors are
/// removed from [`PCI_MSI`].
pub fn disable_msix(child: &PciChild) {
    let (cfg, f) = (child.cfg, &child.function);
    let Some(cap) = caps::find(&f.caps, caps::id::MSIX) else {
        return;
    };
    let at = u16::from(cap.offset);
    let ctl = cfg.read16(f.addr, at + 2);
    cfg.write16(f.addr, at + 2, ctl & !(MSIX_ENABLE | MSIX_FUNCTION_MASK));
    let cmd = cfg.read16(f.addr, COMMAND);
    cfg.write16(f.addr, COMMAND, cmd & !CMD_INTX_DISABLE);
}

/// Turns MSI off on `f` and INTx back on, once its vector is removed.
pub fn disable_msi(child: &PciChild) {
    let (cfg, f) = (child.cfg, &child.function);
    let Some(cap) = caps::find(&f.caps, caps::id::MSI) else {
        return;
    };
    let at = u16::from(cap.offset);
    let ctl = cfg.read16(f.addr, at + 2);
    cfg.write16(f.addr, at + 2, ctl & !MSI_ENABLE);
    let cmd = cfg.read16(f.addr, COMMAND);
    cfg.write16(f.addr, COMMAND, cmd & !CMD_INTX_DISABLE);
}

/// Enables MSI on `f` with one message, masked where the function allows,
/// INTx disabled. Returns the domain input. `ctx` as for [`enable_msix`].
///
/// # Errors
///
/// Why messages could not be enabled; the function is left as it was.
pub fn enable_msi(child: &PciChild, ctx: Option<&Context>) -> Result<u32, MsiError> {
    let (cfg, f) = (child.cfg, &child.function);
    let p = *PLATFORM.get().ok_or(MsiError::Unavailable)?;
    let cap = caps::find(&f.caps, caps::id::MSI).ok_or(MsiError::NoCapability)?;
    let a = f.addr;
    let window = window(p, a, ctx)?;
    let at = u16::from(cap.offset);
    let s = Source::Msi {
        cfg,
        addr: a,
        cap: cap.offset,
    };
    s.set_masked(true);
    // One message (multiple-message enable 0), then enable.
    let ctl = cfg.read16(a, at + 2) & !(7 << 4);
    cfg.write16(a, at + 2, ctl | MSI_ENABLE);
    let cmd = cfg.read16(a, COMMAND);
    cfg.write16(a, COMMAND, cmd | CMD_INTX_DISABLE);
    Ok(PCI_MSI.add(Input { source: s, window }))
}
