// SPDX-License-Identifier: BSD-2-Clause
//! The triggers that start and stop a D700's power management
//! (docs/GRAPHICS.md section 18.27). Nothing here runs at attach: each run
//! is asked for by a sysctl, is made on its own kernel thread, and logs each
//! step before making it, so that a hang names the last one. The order, the
//! checks and the lifecycle are `amdgpu::si::bring_up`'s.
//!
//! - `dev.drmn.N.si_power` (write): 0 makes the checks only, which write
//!   nothing but the power controller's index register; 1 to 5 makes the
//!   checks and then the steps up to that one (golden settings, memory
//!   engine, set up, enable, first switch). One run that writes per boot.
//! - `dev.drmn.N.si_shutdown` (write 1): shut power management down.
//! - `dev.drmn.N.si_state` (read-only): where this GPU's has got to.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use core::sync::atomic::{AtomicBool, Ordering};

use abi::errno::Errno;
use amdgpu::regs::Window;
use amdgpu::si::bring_up::{self, Event, Files, Machine, Power, Step};
use amdgpu::si::dpm::RegisterIo;
use amdgpu::si::firmware::file;
use sched::Sleepable;
use sync::SpinLock;
use vgapci::Aperture;

/// The wait after a step's line is logged, so that it reaches the screen (the
/// terminal draws later than the line is printed) and any listener before
/// the step is made: a hang then has its step named.
const BEFORE_A_STEP_NS: u64 = 1_000_000_000;

/// Where the controller's and the memory engine's firmware are read from.
const FIRMWARE_DIRECTORY: &str = "/lib/firmware/amdgpu";

/// The register window, written as well as read: [`crate::si`]'s attach
/// uses one that drops writes.
struct Writing<'a>(&'a Aperture);

impl Window for Writing<'_> {
    fn read32(&self, offset: usize) -> u32 {
        self.0.read32(offset).unwrap_or(u32::MAX)
    }

    fn write32(&self, offset: usize, value: u32) {
        self.0.write32(offset, value);
    }
}

/// One D700's power management.
pub(crate) struct SiPower {
    aperture: Weak<Aperture>,
    name: String,
    /// A run or a shutdown has the state out.
    busy: AtomicBool,
    state: SpinLock<Power>,
}

impl core::fmt::Debug for SiPower {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SiPower")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl SiPower {
    pub(crate) fn new(name: String, aperture: Weak<Aperture>) -> Self {
        Self {
            aperture,
            name,
            busy: AtomicBool::new(false),
            state: SpinLock::new(Power::default()),
        }
    }

    fn log(&self, args: core::fmt::Arguments<'_>) {
        bus::manager().log(format_args!("{}: {args}", self.name));
    }

    /// Takes the state to work on it, if no one else has it.
    fn take(&self) -> Option<Power> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(core::mem::take(&mut *self.state.lock()))
    }

    fn put(&self, power: Power) {
        *self.state.lock() = power;
        self.busy.store(false, Ordering::Release);
    }

    /// Runs `work` with the machine over this GPU's registers.
    fn with_machine(
        &self,
        s: &Sleepable,
        gpu: &Aperture,
        work: impl FnOnce(&Machine<'_, RegisterIo<'_>>),
    ) {
        let registers = Writing(gpu);
        let delay = |us| bus::manager().delay_us(us);
        let bios = bring_up::bios_registers(&registers, &delay);
        let queue = sched::WaitQueue::new();
        let report = |event| {
            self.log(format_args!("power: {event:?}"));
            if matches!(event, Event::Before(_)) {
                bus::manager().wait_timeout(s, &queue, &mut || false, BEFORE_A_STEP_NS);
            }
        };
        work(&Machine {
            registers: &registers,
            bios: &bios,
            link_status: crate::si::link_status(gpu),
            delay_us: &delay,
            report: &report,
        });
    }

    fn files(&self, s: &Sleepable, gpu: &Aperture) -> Option<Files> {
        let Some(rom) = crate::si::vbios_image(gpu) else {
            self.log(format_args!("power: no video BIOS in VFCT"));
            return None;
        };
        let Some(firmware) = crate::firmware() else {
            self.log(format_args!("power: no firmware reader"));
            return None;
        };
        let read = |name: &str| -> Option<Vec<u8>> {
            let path = alloc::format!("{FIRMWARE_DIRECTORY}/{name}");
            firmware
                .read(s, &path)
                .map_err(|e| self.log(format_args!("power: {path} not read: {e:?}")))
                .ok()
        };
        Some(Files {
            rom,
            controller: read(file::SMC)?,
            memory: read(file::MC)?,
        })
    }

    /// A run: the checks, and the steps up to `last`.
    fn run(&self, s: &Sleepable, power: &mut Power, last: Option<Step>) {
        let Some(gpu) = self.aperture.upgrade() else {
            return;
        };
        let Some(files) = self.files(s, &gpu) else {
            return;
        };
        self.log(format_args!("power: checking, then steps up to {last:?}"));
        let mut wrote = false;
        self.with_machine(s, &gpu, |machine| match power.start(machine, files, last) {
            Ok(()) => {
                wrote = last.is_some();
                self.log(format_args!("power: finished: {}", describe(power)));
            }
            Err(refusal) => self.log(format_args!("power: refused: {refusal:?}")),
        });
        // What the run left, to compare with what attach found.
        if wrote {
            let log = |args: core::fmt::Arguments<'_>| self.log(args);
            crate::si::log_registers(&gpu, &log);
            if matches!(power, Power::Running(_)) {
                crate::si::log_sensors(&gpu, &log);
            }
        }
    }

    /// `si_power`'s write: a run on its own thread.
    fn request(self: &Arc<Self>, number: i32) -> Result<(), Errno> {
        let last = match number {
            0 => None,
            n => Some(Step::from_number(n).ok_or(Errno::EINVAL)?),
        };
        let power = self.take().ok_or(Errno::EBUSY)?;
        self.on_a_thread(power, move |me, s, power| me.run(s, power, last))
    }

    /// Does `work` on a new kernel thread with the state taken.
    fn on_a_thread(
        self: &Arc<Self>,
        power: Power,
        work: impl FnOnce(&Self, &Sleepable, &mut Power) + Send + 'static,
    ) -> Result<(), Errno> {
        // The state goes to the thread through a slot, so that it is not
        // lost if there is no thread.
        let slot = Arc::new(SpinLock::new(Some(power)));
        let (me, theirs) = (Arc::clone(self), Arc::clone(&slot));
        sched::spawn("si-power", sched::Priority::KERNEL, move |s| {
            let taken = theirs.lock().take();
            if let Some(mut power) = taken {
                work(&me, s, &mut power);
                me.put(power);
            }
        })
        .map(|_| ())
        .map_err(|_| {
            if let Some(power) = slot.lock().take() {
                self.put(power);
            }
            Errno::EAGAIN
        })
    }

    fn shut_down_taken(&self, s: &Sleepable, power: &mut Power) {
        if !matches!(power, Power::Running(_)) {
            return;
        }
        let Some(gpu) = self.aperture.upgrade() else {
            self.log(format_args!("power: the registers are gone; not shut down"));
            return;
        };
        self.log(format_args!("power: shutting down"));
        self.with_machine(s, &gpu, |machine| power.shut_down(machine));
        self.log(format_args!("power: {}", describe(power)));
    }

    /// The driver's stop, at a shutdown, a reboot or a detach: shuts down
    /// only what a run here started.
    pub(crate) fn stop(&self, s: &Sleepable) {
        let Some(mut power) = self.take() else {
            self.log(format_args!(
                "power: a run is in progress; not shut down: power off"
            ));
            return;
        };
        self.shut_down_taken(s, &mut power);
        self.put(power);
    }

    fn state(&self) -> String {
        // Taken, not locked, while it is put into words, which allocates.
        let Some(power) = self.take() else {
            return "a run is in progress".into();
        };
        let words = describe(&power);
        self.put(power);
        words
    }
}

fn describe(power: &Power) -> String {
    match power {
        Power::Untouched => "untouched".into(),
        Power::Stopped(step) => alloc::format!("stopped after {step:?}, as asked; power off"),
        Power::Running(_) => "running".into(),
        Power::Failed(failure) => alloc::format!("failed: {failure:?}; power off"),
        Power::ShutDown(Ok(())) => "shut down; power off".into(),
        Power::ShutDown(Err(failures)) => {
            alloc::format!("shut down with failures: {failures:?}; power off")
        }
    }
}

/// The sysctls for `power`, under `node`.
pub(crate) fn publish(t: &mut sysctl::Tree, node: sysctl::NodeId, power: &Arc<SiPower>) {
    let p = Arc::clone(power);
    let _ = t.add_value(
        node,
        sysctl::Number::Auto,
        "si_state",
        "Where this GPU's power management has got to",
        sysctl::Value::Str(Box::new(move |out| out.push_str(&p.state()))),
    );
    if !crate::debug_enabled() {
        return;
    }
    let p = Arc::clone(power);
    crate::control::trigger_with(
        t,
        node,
        "si_power",
        "Write 0 for the checks alone, or 1 to 5 to run the steps up to that one",
        move |n| p.request(n),
    );
    let p = Arc::clone(power);
    crate::control::trigger(
        t,
        node,
        "si_shutdown",
        "Write 1 to shut power management down",
        move || {
            let power = p.take().ok_or(Errno::EBUSY)?;
            p.on_a_thread(power, |me, s, power| me.shut_down_taken(s, power))
        },
    );
}
