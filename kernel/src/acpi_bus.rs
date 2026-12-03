// SPDX-License-Identifier: BSD-2-Clause
//! The kernel services behind the ACPI bus (`sys/acpi`): physical memory
//! and ports for AML operation regions, configuration space, time, and
//! interrupt routing.

#![allow(
    clippy::cast_possible_truncation,
    reason = "region accesses narrow values to the declared access width"
)]

use alloc::string::String;
use alloc::vec::Vec;

use addr::PhysAddr;
use sync::SpinLock;

/// Device pages AML has touched, mapped once and kept, as FreeBSD's
/// `AcpiOsMapMemory` mappings are for the regions AML declares.
static MAPPED: SpinLock<Vec<(u64, u64)>> = SpinLock::new(Vec::new());

/// The virtual address of `pa`, through the DMAP for RAM or a cached
/// uncached mapping for anything else. The access must not cross a page.
fn va_of(pa: u64, bytes: u8) -> Option<u64> {
    let end = pa.checked_add(u64::from(bytes))?;
    if pa / 4096 != (end - 1) / 4096 {
        return None;
    }
    let in_ram = crate::boot::memory_map().iter().any(|r| {
        let range = r.range();
        r.kind.is_ram() && range.start.get() <= pa && end <= range.end.get()
    });
    if in_ram {
        return bootproto::layout::dmap(PhysAddr::new(pa)).map(|v| v.get());
    }
    let page = pa & !4095;
    let mut m = MAPPED.lock();
    let base = match m.iter().find(|(p, _)| *p == page) {
        Some(&(_, va)) => va,
        None => {
            let va = crate::mm::map_device(PhysAddr::new(page), 4096).ok()?.get();
            m.push((page, va));
            va
        }
    };
    Some(base + (pa - page))
}

struct KernelAcpi;

impl acpi::Ops for KernelAcpi {
    fn mem_read(&self, pa: u64, bytes: u8) -> Option<u64> {
        if !matches!(bytes, 1 | 2 | 4 | 8) {
            return None;
        }
        let va = va_of(pa, bytes)?;
        let p = core::ptr::with_exposed_provenance::<u8>(usize::try_from(va).ok()?);
        if bytes > 1 && pa.is_multiple_of(u64::from(bytes)) {
            // One access of the declared width: registers can have read
            // side effects.
            // SAFETY: `va_of` gave a mapping covering `bytes` bytes (RAM
            // in the DMAP, or a device page mapped for AML), aligned to
            // the width, which is 2, 4 or 8 (checked above), so the last
            // arm reads 8 bytes only when 8 were asked for.
            return Some(unsafe {
                match bytes {
                    2 => u64::from(p.cast::<u16>().read_volatile()),
                    4 => u64::from(p.cast::<u32>().read_volatile()),
                    _ => p.cast::<u64>().read_volatile(),
                }
            });
        }
        let mut v = 0u64;
        for i in 0..bytes {
            // SAFETY: as above; byte accesses avoid misaligned wider ones.
            v |= u64::from(unsafe { p.add(usize::from(i)).read_volatile() }) << (8 * i);
        }
        Some(v)
    }

    fn mem_write(&self, pa: u64, bytes: u8, v: u64) -> Option<()> {
        if !matches!(bytes, 1 | 2 | 4 | 8) {
            return None;
        }
        let va = va_of(pa, bytes)?;
        let p = core::ptr::with_exposed_provenance_mut::<u8>(usize::try_from(va).ok()?);
        if bytes > 1 && pa.is_multiple_of(u64::from(bytes)) {
            // SAFETY: as in `mem_read`, aligned to the width, which is
            // 2, 4 or 8 (checked above; the last arm writes 8 bytes).
            // AML may name any address, RAM the kernel uses included, and
            // the write then goes through the DMAP: the firmware's AML is
            // trusted code, which FreeBSD lets write memory the same way.
            unsafe {
                match bytes {
                    2 => p.cast::<u16>().write_volatile(v as u16),
                    4 => p.cast::<u32>().write_volatile(v as u32),
                    _ => p.cast::<u64>().write_volatile(v),
                }
            }
        } else {
            for i in 0..bytes {
                // SAFETY: as in `mem_read`.
                unsafe { p.add(usize::from(i)).write_volatile((v >> (8 * i)) as u8) };
            }
        }
        Some(())
    }

    #[cfg(target_arch = "x86_64")]
    fn io_read(&self, port: u16, bytes: u8) -> Option<u32> {
        // SAFETY: AML declared this port in an operation region; FreeBSD
        // lets firmware's AML access its own ports the same way.
        Some(unsafe {
            match bytes {
                1 => u32::from(crate::arch::cpu::inb(port)),
                2 => u32::from(crate::arch::cpu::inw(port)),
                _ => crate::arch::cpu::inl(port),
            }
        })
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn io_read(&self, _port: u16, _bytes: u8) -> Option<u32> {
        None
    }

    #[cfg(target_arch = "x86_64")]
    fn io_write(&self, port: u16, bytes: u8, v: u32) -> Option<()> {
        // SAFETY: as in `io_read`.
        unsafe {
            match bytes {
                1 => crate::arch::cpu::outb(port, v as u8),
                2 => crate::arch::cpu::outw(port, v as u16),
                _ => crate::arch::cpu::outl(port, v),
            }
        }
        Some(())
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn io_write(&self, _port: u16, _bytes: u8, _v: u32) -> Option<()> {
        None
    }

    fn pci_config(&self, a: pci::PciAddress) -> Option<&'static (dyn pci::ConfigSpace + Sync)> {
        crate::pci::config_for(a)
    }

    fn sleep_ms(&self, s: &sched::Sleepable, ms: u64) {
        crate::time::sleep_ns(s, ms.saturating_mul(1_000_000));
    }

    fn stall_us(&self, us: u64) {
        let ticks = u128::from(us) * u128::from(crate::time::frequency()) / 1_000_000;
        let start = crate::time::counter();
        while u128::from(crate::time::counter().wrapping_sub(start)) < ticks {
            core::hint::spin_loop();
        }
    }

    fn timer_100ns(&self) -> u64 {
        let f = u128::from(crate::time::frequency().max(1));
        (u128::from(crate::time::counter()) * 10_000_000 / f) as u64
    }

    fn gsi(&self, gsi: u32) -> Option<(&'static dyn irq::IrqDomain, u32)> {
        Some((crate::intc::gsi_domain(), gsi))
    }

    #[cfg(target_arch = "x86_64")]
    fn isa_irq(&self, irq: u8) -> (u32, irq::Trigger, irq::Polarity) {
        crate::intc::isa_irq(irq)
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn isa_irq(&self, irq: u8) -> (u32, irq::Trigger, irq::Polarity) {
        (u32::from(irq), irq::Trigger::Edge, irq::Polarity::High)
    }

    fn definition_blocks(&self) -> Vec<&'static [u8]> {
        let mut out = Vec::new();
        let Some(t) = crate::acpi::tables() else {
            return out;
        };
        let dsdt = crate::acpi::find(*b"FACP")
            .and_then(|f| acpi_tables::fadt::parse(&f).ok())
            .and_then(|f| f.dsdt())
            .and_then(|pa| t.read(pa).ok());
        out.extend(dsdt.map(|d| d.bytes()));
        out.extend(
            t.iter()
                .filter_map(Result::ok)
                .filter(|s| s.signature() == *b"SSDT")
                .map(|s| s.bytes()),
        );
        out
    }

    fn oem_description(&self) -> String {
        let Some(t) = crate::acpi::tables() else {
            return String::new();
        };
        let x = t.xsdt();
        // As FreeBSD builds it: each field whole, trailing whitespace
        // trimmed (a NUL stops the trim), joined by a space, and the
        // result read as a C string. bhyve's "BVFACP \0" keeps its space.
        let mut b: Vec<u8> = Vec::new();
        let trim = |b: &mut Vec<u8>| {
            while b.last().is_some_and(u8::is_ascii_whitespace) {
                b.pop();
            }
        };
        b.extend_from_slice(x.oem_id());
        trim(&mut b);
        b.push(b' ');
        b.extend_from_slice(x.oem_table_id());
        trim(&mut b);
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf8_lossy(&b[..end]).into()
    }

    #[cfg(target_arch = "x86_64")]
    fn fixed_hardware(&self) -> Option<acpi::FixedHardware> {
        let f = crate::acpi::find(*b"FACP")?;
        let f = acpi_tables::fadt::parse(&f).ok()?;
        if f.flags().is_some_and(|fl| fl.hw_reduced_acpi()) {
            return None;
        }
        let block = |g: Option<acpi_tables::Gas>, len: Option<u8>| {
            let g = g.filter(|g| g.address != 0)?;
            let space = match g.space {
                acpi_tables::AddressSpace::Io => acpi::Space::Io,
                acpi_tables::AddressSpace::Memory => acpi::Space::Memory,
                _ => return None,
            };
            Some(acpi::Block {
                space,
                address: g.address,
                len: len.filter(|&l| l > 0)?,
            })
        };
        let (gsi, trigger, polarity) = crate::intc::sci_irq(u8::try_from(f.sci_interrupt()?).ok()?);
        let (domain, hw) = self.gsi(gsi)?;
        Some(acpi::FixedHardware {
            sci: bus::Resource::Irq {
                domain,
                hw,
                trigger,
                polarity,
            },
            pm1a: block(f.pm1a_event_block(), f.pm1_event_len())?,
            pm1b: block(f.pm1b_event_block(), f.pm1_event_len()),
            pm1a_control: block(f.pm1a_control_block(), f.pm1_control_len()),
            pm1b_control: block(f.pm1b_control_block(), f.pm1_control_len()),
            gpe0: block(f.gpe0_block(), f.gpe0_len()),
            gpe1: block(f.gpe1_block(), f.gpe1_len()).zip(f.gpe1_base()),
            smi_command: f
                .smi_command_port()
                .and_then(|p| u16::try_from(p).ok())
                .zip(f.acpi_enable_disable().map(|(on, _)| on)),
            power_button: !f.flags().is_some_and(|fl| fl.pwr_button()),
            pm_timer_bits: f.pm_timer().map(|t| t.bits),
            pm_timer: f.pm_timer().and_then(|t| block(Some(t.block), Some(4))),
        })
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn fixed_hardware(&self) -> Option<acpi::FixedHardware> {
        None
    }

    fn power_button(&self) {
        POWER_BUTTON_PRESSES.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        if POWER_BUTTON_TEST.load(core::sync::atomic::Ordering::Acquire) {
            return;
        }
        kprintln!("acpi: power button pressed: powering off");
        power_off_nicely();
    }

    fn critical_temperature(&self) {
        kprintln!("acpi: critical temperature: powering off");
        power_off_nicely();
    }

    fn cpu_of_uid(&self, uid: u32) -> Option<u32> {
        crate::topology::cpu_of_uid(uid).map(|c| c.0)
    }

    #[cfg(target_arch = "x86_64")]
    fn cpu_children(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("coretemp", "CPU On-Die Thermal Sensors"),
            ("hwpstate_amd", "AMD CPU performance control"),
        ]
    }

    #[cfg(target_arch = "aarch64")]
    fn ffh_read(&self, address: u64) -> Option<u64> {
        match address {
            0 => crate::arch::cpu::amu_core_cycles(),
            1 => crate::arch::cpu::amu_constant_cycles(),
            _ => None,
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn ffh_constant_hz(&self) -> Option<u64> {
        crate::arch::cpu::has_amu().then(crate::time::frequency)
    }

    fn log(&self, args: core::fmt::Arguments<'_>) {
        kprintln!("{args}");
    }

    fn platforms(&self) -> &'static [&'static dyn acpi_platform::PlatformSource] {
        driver_table::PLATFORMS
    }

    fn firmware_identity(&self) -> acpi_platform::FirmwareIdentity {
        let mut id = acpi_platform::FirmwareIdentity::default();
        if let Some(t) = crate::acpi::tables() {
            let x = t.xsdt();
            id.oem_id.copy_from_slice(x.oem_id());
            id.oem_table_id.copy_from_slice(x.oem_table_id());
            id.oem_revision = x.oem_revision();
        }
        // The loader put the SMBIOS system strings in the environment, as
        // FreeBSD's does; FreeBSD's `acpi_apple_darwin_osi` reads the maker
        // from there too.
        let env = |name: &[u8]| {
            crate::kenv::get(name)
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default()
        };
        id.system.maker = env(b"smbios.system.maker");
        id.system.product = env(b"smbios.system.product");
        id.system.family = env(b"smbios.system.family");
        id
    }

    fn tunable(&self, name: &str) -> Option<String> {
        crate::kenv::get(name.as_bytes()).map(|v| String::from_utf8_lossy(&v).into_owned())
    }

    fn iort(&self) -> Option<acpi_tables::Sdt<'static>> {
        crate::acpi::find(*b"IORT")
    }

    #[cfg(target_arch = "aarch64")]
    fn ecam(&self, segment: u32, bus: u8) -> Option<(u64, u64)> {
        crate::pci::ecam_extent(segment, bus)
    }

    fn dma_controllers(&self) -> Vec<acpi::DmaController> {
        let Some(c) = crate::acpi::find(*b"CSRT").and_then(|t| acpi_tables::csrt::parse(&t).ok())
        else {
            return Vec::new();
        };
        c.groups()
            .filter_map(|g| g.ok()?.dma_controller())
            .map(|d| acpi::DmaController {
                mmio_base: d.mmio_base,
                requests: d.base_request_line..d.base_request_line.saturating_add(d.request_lines),
            })
            .collect()
    }
}

/// Power button presses seen.
pub(crate) static POWER_BUTTON_PRESSES: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// Set while a test presses the button: presses are counted, not acted on.
#[cfg_attr(not(feature = "ktest"), allow(dead_code))]
pub(crate) static POWER_BUTTON_TEST: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

static OPS: KernelAcpi = KernelAcpi;

/// Powers off as `shutdown_nice(RB_POWEROFF)` does, from a thread of its
/// own: the caller (the AML, SCI, or a thermal zone's thread) is under
/// acpi0, which shutdown detaches. With init, it is asked
/// (`acpi_system_eventhandler_sleep` for S5); without, the power goes off.
fn power_off_nicely() {
    let _ = sched::spawn("shutdown", sched::Priority::KERNEL, |s| {
        if crate::proc::find(crate::proc::INIT).is_some() {
            crate::shutdown::shutdown_nice(s, crate::shutdown::RB_POWEROFF);
        } else {
            crate::power_off(s)
        }
    });
}

/// CPU capacities from `_CPC`, where firmware gives performance levels.
pub(crate) fn apply_cppc(s: &sched::Sleepable) {
    let Some(svc) = acpi::service() else { return };
    let levels = svc.run(s, |interp, host| acpi::cpc::levels(interp, host, &OPS));
    let levels: Vec<(u32, u64)> = levels.iter().map(|c| (c.uid, c.highest)).collect();
    if !levels.is_empty() {
        crate::topology::apply_cppc(&levels);
    }
}

/// Loads the AML namespace on its own thread. Returns whether ACPI is
/// usable.
pub(crate) fn init(s: &sched::Sleepable) -> bool {
    match acpi::init(&OPS, s) {
        Some(l) => {
            kprintln!(
                "acpi: {} definition block(s), {} namespace nodes{}{}{}",
                l.tables,
                l.nodes,
                if l.failed > 0 {
                    alloc::format!(", {} failed", l.failed)
                } else {
                    String::new()
                },
                if l.warnings > 0 {
                    alloc::format!(", {} load warning(s)", l.warnings)
                } else {
                    String::new()
                },
                if l.init_errors > 0 {
                    alloc::format!(", {} _STA/_INI error(s)", l.init_errors)
                } else {
                    String::new()
                },
            );
            crate::sysctl::with(s, acpi::battery::add_sysctl);
            true
        }
        None => false,
    }
}
