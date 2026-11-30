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
//! - `dev.drmn.N.si_allow_display` (write 1 or 0): whether a run may be made
//!   on a GPU that shows a picture; 0 unless written.
//! - `dev.drmn.N.si_shutdown` (write 1): shut power management down.
//! - `dev.drmn.N.si_state` (read-only): where this GPU's has got to.
//!
//! While power management runs, a thread of its own watches the GPU's
//! temperature every second, and the Mac's power limit as soon as `asmc` says
//! it changed.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use core::sync::atomic::{AtomicBool, Ordering};

use abi::errno::Errno;
use amdgpu::regs::Window;
use amdgpu::si::bring_up::{self, Event, Files, Machine, Pictures, Power, Step};
use amdgpu::si::dpm::RegisterIo;
use amdgpu::si::firmware::file;
use sched::{Sleepable, WaitQueue};
use sync::SpinLock;
use vgapci::Aperture;

/// The wait after a step's line is logged, so that it reaches the screen (the
/// terminal draws later than the line is printed) and any listener before
/// the step is made: a hang then has its step named.
const BEFORE_A_STEP_NS: u64 = 1_000_000_000;

/// How often the watching looks at the temperature.
const WATCH_EVERY_NS: u64 = 1_000_000_000;
/// How long a shutdown waits for whoever has the state, in waits of
/// [`WAIT_NS`]: longer than a whole run with its pauses.
const WAITS: u32 = 3_000;
const WAIT_NS: u64 = 10_000_000;

/// Where the controller's and the memory engine's firmware are read from.
const FIRMWARE_DIRECTORY: &str = "/lib/firmware/amdgpu";

/// The register window, written as well as read: [`crate::amd::si`]'s attach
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
    /// A run, a look or a shutdown has the state out.
    busy: AtomicBool,
    state: SpinLock<Power>,
    /// The state in words, as it was last put back.
    words: SpinLock<Arc<str>>,
    /// Runs on a GPU with a picture are allowed.
    allow_display: AtomicBool,
    /// A thread is watching: there is never a second.
    watching: AtomicBool,
    /// The driver is stopping: the watching ends.
    stopping: AtomicBool,
    /// The Mac's limit changed: the watching looks at once.
    limit_changed: AtomicBool,
    wake: WaitQueue,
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
            words: SpinLock::new(describe(&Power::default()).into()),
            allow_display: AtomicBool::new(false),
            watching: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            limit_changed: AtomicBool::new(false),
            wake: WaitQueue::new(),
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

    /// [`SiPower::take`], waiting for whoever has it, for a bounded time.
    fn take_waiting(&self, s: &Sleepable) -> Option<Power> {
        for _ in 0..WAITS {
            if let Some(power) = self.take() {
                return Some(power);
            }
            self.sleep(s, WAIT_NS);
        }
        self.take()
    }

    fn put(&self, power: Power) {
        // Put into words before the locks: that allocates.
        let words: Arc<str> = describe(&power).into();
        *self.words.lock() = words;
        *self.state.lock() = power;
        self.busy.store(false, Ordering::Release);
    }

    fn sleep(&self, s: &Sleepable, ns: u64) {
        let queue = WaitQueue::new();
        bus::manager().wait_timeout(s, &queue, &mut || false, ns);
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
        let now = || sched::now_ns() / 1000;
        let bios = bring_up::bios_registers(&registers, &delay);
        let report = |event| {
            self.log(format_args!("power: {event:?}"));
            if matches!(event, Event::Before(_)) {
                self.sleep(s, BEFORE_A_STEP_NS);
            }
        };
        work(&Machine {
            registers: &registers,
            bios: &bios,
            link_status: crate::amd::si::link_status(gpu),
            delay_us: &delay,
            now_us: &now,
            report: &report,
        });
    }

    fn files(&self, s: &Sleepable, gpu: &Aperture) -> Option<Files> {
        let Some(rom) = crate::amd::si::vbios_image(gpu) else {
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

    /// A run: the checks, and the steps up to `last`. Whether it started
    /// power management that is to be watched.
    fn run(&self, s: &Sleepable, power: &mut Power, last: Option<Step>) -> bool {
        let Some(gpu) = self.aperture.upgrade() else {
            return false;
        };
        let Some(files) = self.files(s, &gpu) else {
            return false;
        };
        self.log(format_args!("power: checking, then steps up to {last:?}"));
        // Relaxed: a setting, read once for the run.
        let pictures = if self.allow_display.load(Ordering::Relaxed) {
            Pictures::Allowed
        } else {
            Pictures::Refused
        };
        let mut wrote = false;
        let mut watched = false;
        self.with_machine(s, &gpu, |machine| {
            match power.start(machine, files, last, pictures) {
                Ok(to_watch) => {
                    watched = to_watch;
                    wrote = last.is_some();
                    self.log(format_args!("power: finished: {}", describe(power)));
                }
                Err(refusal) => self.log(format_args!("power: refused: {refusal:?}")),
            }
        });
        // What the run left, to compare with what attach found.
        if wrote {
            let log = |args: core::fmt::Arguments<'_>| self.log(args);
            crate::amd::si::log_registers(&gpu, &log);
            if matches!(power, Power::Running(_)) {
                crate::amd::si::log_sensors(&gpu, &log);
            }
        }
        watched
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

    /// Does `work` on a new kernel thread with the state taken. If it says
    /// so, the thread then watches over power management.
    fn on_a_thread(
        self: &Arc<Self>,
        power: Power,
        work: impl FnOnce(&Self, &Sleepable, &mut Power) -> bool + Send + 'static,
    ) -> Result<(), Errno> {
        // The state goes to the thread through a slot, so that it is not
        // lost if there is no thread.
        let slot = Arc::new(SpinLock::new(Some(power)));
        let (me, theirs) = (Arc::clone(self), Arc::clone(&slot));
        sched::spawn("si-power", sched::Priority::KERNEL, move |s| {
            let taken = theirs.lock().take();
            if let Some(mut power) = taken {
                let watch = work(&me, s, &mut power);
                me.put(power);
                if watch {
                    me.watch(s);
                }
            }
        })
        .map(|_| ())
        .map_err(|_| {
            let unused = slot.lock().take();
            if let Some(power) = unused {
                self.put(power);
            }
            Errno::EAGAIN
        })
    }

    /// Watches over running power management: every second, and when `asmc`
    /// says the Mac's limit changed. Ends when it no longer runs.
    fn watch(self: &Arc<Self>, s: &Sleepable) {
        if self.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        // The listener only wakes this thread, which reads the limit itself:
        // `asmc` calls it without a context to work in, and its first call,
        // of the limit at registering, may arrive after a later change's.
        let me = Arc::downgrade(self);
        let listener: asmc::LimitFn = Arc::new(move |_| {
            if let Some(me) = me.upgrade() {
                me.limit_changed.store(true, Ordering::Release);
                me.wake.wake_all();
            }
        });
        asmc::on_platform_limit(Arc::clone(&listener));
        self.log(format_args!("power: watching heat and the power limit"));
        while !self.stopping.load(Ordering::Acquire) {
            // Whoever else has the state is soon done: look again later.
            if let Some(mut power) = self.take() {
                let running = self.look(s, &mut power);
                self.put(power);
                if !running {
                    break;
                }
            }
            bus::manager().wait_timeout(
                s,
                &self.wake,
                &mut || {
                    self.limit_changed.swap(false, Ordering::AcqRel)
                        || self.stopping.load(Ordering::Acquire)
                },
                WATCH_EVERY_NS,
            );
        }
        asmc::off_platform_limit(&listener);
        self.watching.store(false, Ordering::Release);
        self.log(format_args!("power: no longer watching"));
    }

    /// One look. Whether power management still runs.
    fn look(&self, s: &Sleepable, power: &mut Power) -> bool {
        let Some(gpu) = self.aperture.upgrade() else {
            return false;
        };
        let mut looked = None;
        self.with_machine(s, &gpu, |machine| {
            looked = power.supervise(machine, asmc::platform_limit());
        });
        match looked {
            Some(Ok(look)) if look.gpu_heat.is_some() || look.platform_limit.is_some() => {
                self.log(format_args!("power: {look:?}"));
                let log = |args: core::fmt::Arguments<'_>| self.log(args);
                crate::amd::si::log_sensors(&gpu, &log);
            }
            Some(Err(e)) => self.log(format_args!(
                "power: watching failed: {e:?}: {}",
                describe(power)
            )),
            _ => {}
        }
        matches!(power, Power::Running(_))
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

    /// The driver's stop, at a shutdown, a reboot or a detach: ends the
    /// watching, waits for whoever has the state, and shuts down only what a
    /// run here started.
    pub(crate) fn stop(&self, s: &Sleepable) {
        self.stopping.store(true, Ordering::Release);
        self.wake.wake_all();
        let Some(mut power) = self.take_waiting(s) else {
            self.log(format_args!("power: still busy; not shut down: power off"));
            return;
        };
        self.shut_down_taken(s, &mut power);
        self.put(power);
    }

    fn state(&self) -> Arc<str> {
        Arc::clone(&self.words.lock())
    }
}

fn describe(power: &Power) -> String {
    match power {
        Power::Untouched => "untouched".into(),
        Power::Stopped(step) => alloc::format!("stopped after {step:?}, as asked; power off"),
        Power::Running(_) => "running".into(),
        Power::Failed(failure) => alloc::format!("failed: {failure:?}; power off"),
        Power::ShutDown(Ok(())) => "shut down; power off".into(),
        Power::Abandoned { error, shutdown } => {
            alloc::format!("a switch failed ({error:?}), shut down ({shutdown:?}); power off")
        }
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
        sysctl::Value::Str(Box::new(move |out| {
            if p.busy.load(Ordering::Acquire) {
                out.push_str("busy; last: ");
            }
            out.push_str(&p.state());
        })),
    );
    if !crate::debug_enabled() {
        return;
    }
    let p = Arc::clone(power);
    crate::sysctls::trigger_with(
        t,
        node,
        "si_power",
        "Write 0 for the checks alone, or 1 to 5 to run the steps up to that one",
        move |n| p.request(n),
    );
    let p = Arc::clone(power);
    crate::sysctls::trigger_with(
        t,
        node,
        "si_allow_display",
        "Write 1 to allow runs on a GPU showing a picture (the memory is retrained under it)",
        move |n| {
            let allow = match n {
                0 => false,
                1 => true,
                _ => return Err(Errno::EINVAL),
            };
            // Relaxed: a setting, read once by each run.
            p.allow_display.store(allow, Ordering::Relaxed);
            Ok(())
        },
    );
    let p = Arc::clone(power);
    crate::sysctls::trigger(
        t,
        node,
        "si_shutdown",
        "Write 1 to shut power management down",
        move || {
            // On a thread, which can wait for a look in progress.
            let me = Arc::clone(&p);
            sched::spawn("si-shutdown", sched::Priority::KERNEL, move |s| {
                match me.take_waiting(s) {
                    Some(mut power) => {
                        me.shut_down_taken(s, &mut power);
                        me.put(power);
                    }
                    None => me.log(format_args!("power: still busy; not shut down")),
                }
            })
            .map(|_| ())
            .map_err(|_| Errno::EAGAIN)
        },
    );
}
