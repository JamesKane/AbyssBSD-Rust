// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The controller's transport against a model of it: its memory behind the
//! index and data pair, its reset and clock bits, and its messages, with a
//! trace of what it was asked.

use core::cell::{Cell, RefCell};

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::firmware::{self, SMC_RAM_END};
use super::smc::*;
use crate::regs::Window;

/// What happened, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A message and the argument register as it was sent.
    Message(u32, u32),
    /// The reset bit changed to this.
    Reset(bool),
    /// The clock changed to this.
    Clock(bool),
}

/// The model. It starts in reset, as an unloaded controller is.
pub(crate) struct Model {
    memory: RefCell<Vec<u32>>,
    index: Cell<u32>,
    registers: RefCell<BTreeMap<usize, u32>>,
    reset_cntl: Cell<u32>,
    clock_cntl: Cell<u32>,
    response: Cell<u32>,
    /// What it answers each message with; 0 is never answering.
    pub(crate) answer: Cell<u32>,
    /// A message it answers with a failure instead.
    pub(crate) refuse: Cell<Option<u32>>,
    /// Whether a halt stops it executing.
    pub(crate) halts: Cell<bool>,
    pub(crate) trace: RefCell<Vec<Event>>,
    /// Reads of `CB_CGTT_SCLK_CTRL` since the last reset.
    dummy_reads: Cell<u32>,
    pub(crate) waited_us: Cell<u64>,
}

impl Model {
    pub(crate) fn new() -> Self {
        Self {
            memory: RefCell::new(alloc::vec![0; SMC_RAM_END as usize / 4]),
            index: Cell::new(0),
            registers: RefCell::default(),
            reset_cntl: Cell::new(IN_RESET),
            clock_cntl: Cell::new(CLOCK_DISABLE),
            response: Cell::new(0),
            answer: Cell::new(RESULT_OK),
            refuse: Cell::new(None),
            halts: Cell::new(true),
            trace: RefCell::default(),
            dummy_reads: Cell::new(0),
            waited_us: Cell::new(0),
        }
    }

    /// Its indirect registers, apart from the reset and clock bits.
    fn is_register(address: u32) -> bool {
        address >= SMC_RAM_END
    }

    /// Every register written, by its offset (or its indirect address).
    pub(crate) fn registers(&self) -> BTreeMap<usize, u32> {
        self.registers.borrow().clone()
    }

    pub(crate) fn word(&self, address: u32) -> u32 {
        self.memory.borrow()[address as usize / 4]
    }

    pub(crate) fn set_word(&self, address: u32, value: u32) {
        self.memory.borrow_mut()[address as usize / 4] = value;
    }

    fn register(&self, offset: usize) -> u32 {
        self.registers.borrow().get(&offset).copied().unwrap_or(0)
    }

    /// The word the data register shows, advancing the index if asked.
    fn advance(&self) -> u32 {
        let at = self.index.get();
        if self.register(reg::ACCESS_CNTL) & 1 != 0 {
            self.index.set(at.wrapping_add(4));
        }
        at
    }
}

impl Window for Model {
    fn read32(&self, offset: usize) -> u32 {
        match offset {
            reg::DATA => match self.advance() {
                indirect::RESET_CNTL => self.reset_cntl.get(),
                indirect::CLOCK_CNTL => self.clock_cntl.get(),
                at if Self::is_register(at) => self.register(at as usize),
                at => self.word(at),
            },
            reg::RESPONSE => self.response.get(),
            reg::CB_CGTT_SCLK_CTRL => {
                self.dummy_reads.set(self.dummy_reads.get() + 1);
                0
            }
            _ => self.register(offset),
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        match offset {
            reg::INDEX => self.index.set(value),
            reg::DATA => match self.advance() {
                indirect::RESET_CNTL => {
                    let (was, now) = (self.reset_cntl.get() & IN_RESET, value & IN_RESET);
                    // Every write into reset has its reads, whether or not it
                    // was in reset already.
                    let reads = if now != 0 {
                        self.dummy_reads.replace(0)
                    } else {
                        0
                    };
                    if was != now {
                        if now != 0 {
                            assert_eq!(reads, 4, "reset without its reads");
                        }
                        self.trace.borrow_mut().push(Event::Reset(now != 0));
                    }
                    self.reset_cntl.set(value);
                }
                indirect::CLOCK_CNTL => {
                    let on = value & CLOCK_DISABLE == 0;
                    if on != (self.clock_cntl.get() & CLOCK_DISABLE == 0) {
                        self.trace.borrow_mut().push(Event::Clock(on));
                    }
                    let running = on && self.reset_cntl.get() & IN_RESET == 0;
                    self.clock_cntl
                        .set(value & !EXECUTING | if running { EXECUTING } else { 0 });
                }
                at if Self::is_register(at) => {
                    // Kept by address, which no register offset reaches.
                    self.registers.borrow_mut().insert(at as usize, value);
                }
                at => self.set_word(at, value),
            },
            reg::MESSAGE => {
                let argument = self.register(reg::ARGUMENT);
                self.trace
                    .borrow_mut()
                    .push(Event::Message(value, argument));
                self.response.set(if self.refuse.get() == Some(value) {
                    0xff
                } else {
                    self.answer.get()
                });
                if value == Message::Halt as u32 && self.halts.get() {
                    self.clock_cntl.set(self.clock_cntl.get() & !EXECUTING);
                }
                if value == Message::Resume as u32 {
                    self.clock_cntl.set(self.clock_cntl.get() | EXECUTING);
                }
            }
            _ => {
                self.registers.borrow_mut().insert(offset, value);
            }
        }
    }
}

/// A started controller over `model`, with its start forgotten from the
/// trace.
fn running<'a>(model: &'a Model, delay: &'a dyn Fn(u64)) -> Controller<'a> {
    let mut c = Controller::new(model, delay);
    c.start().unwrap();
    model.trace.borrow_mut().clear();
    c
}

#[test]
fn memory_is_reached_through_the_pair_and_bounded() {
    let model = Model::new();
    let delay = |_| {};
    let mut c = Controller::new(&model, &delay);
    c.write(0x100, 0x1234_5678).unwrap();
    assert_eq!(c.read(0x100), Ok(0x1234_5678));
    assert_eq!(c.read(SMC_RAM_END - 4), Ok(0));
    for bad in [2, SMC_RAM_END, u32::MAX - 3] {
        assert_eq!(c.read(bad), Err(Error::Address(bad)));
        assert_eq!(c.write(bad, 1), Err(Error::Address(bad)));
    }
}

#[test]
fn a_copy_is_big_endian_and_keeps_what_follows_it() {
    let model = Model::new();
    let delay = |_| {};
    let mut c = Controller::new(&model, &delay);
    model.set_word(4, 0xaabb_ccdd);
    c.copy(0, &[1, 2, 3, 4, 5, 6]).unwrap();
    assert_eq!((model.word(0), model.word(4)), (0x0102_0304, 0x0506_ccdd));
    // Past the end: nothing at all is written.
    assert!(c.copy(SMC_RAM_END - 4, &[9; 5]).is_err());
    assert_eq!(model.word(SMC_RAM_END - 4), 0);
    assert!(c.copy(2, &[9]).is_err());
    c.copy(SMC_RAM_END - 4, &[9; 3]).unwrap();
    assert_eq!(model.word(SMC_RAM_END - 4), 0x0909_0900);
}

#[test]
fn start_puts_the_jump_first_then_releases_reset_and_clocks_it() {
    let model = Model::new();
    let delay = |_| {};
    let mut c = Controller::new(&model, &delay);
    assert!(!c.is_running());
    assert_eq!(c.send(Message::Resume), Err(Error::NotRunning));
    c.start().unwrap();
    assert_eq!(model.word(0), 0x0e00_4040);
    assert!(c.is_running());
    c.stop();
    assert_eq!(
        *model.trace.borrow(),
        [
            Event::Reset(false),
            Event::Clock(true),
            Event::Reset(true),
            Event::Clock(false)
        ]
    );
}

#[test]
fn a_message_ends_in_done_a_refusal_or_a_timeout() {
    let model = Model::new();
    let waited = |us| model.waited_us.set(model.waited_us.get() + us);
    let mut c = running(&model, &waited);
    assert_eq!(c.send(Message::NoForcedLevel), Ok(()));
    // Only the answer's low byte counts.
    model.answer.set(0x100 | RESULT_OK);
    assert_eq!(c.send(Message::NoForcedLevel), Ok(()));
    model.answer.set(0xff);
    assert_eq!(
        c.send(Message::SwitchToSoftwareState),
        Err(Error::Refused(Message::SwitchToSoftwareState, 0xff))
    );
    model.answer.set(0);
    assert_eq!(
        c.send(Message::Resume),
        Err(Error::Timeout(Message::Resume))
    );
    assert_eq!(model.waited_us.get(), 100_000);
}

#[test]
fn halting_waits_for_it_to_stop_and_resuming_flushes_first() {
    let model = Model::new();
    let delay = |_| {};
    let mut c = running(&model, &delay);
    assert_eq!(c.halt(), Ok(true));
    assert_eq!(c.resume(), Ok(()));
    assert_eq!(
        *model.trace.borrow(),
        [
            Event::Message(0x10, 0),
            Event::Message(0x80, 0),
            Event::Message(0x11, 0)
        ]
    );
    let stuck = Model::new();
    stuck.halts.set(false);
    assert_eq!(running(&stuck, &delay).halt(), Ok(false));
}

#[test]
fn forcing_levels_sends_the_references_messages() {
    let model = Model::new();
    let delay = |_| {};
    let mut c = running(&model, &delay);
    c.restrict_before_switch().unwrap();
    c.force(Forced::Low, 3).unwrap();
    c.force(Forced::Auto, 4).unwrap();
    let sent: Vec<(u32, u32)> = model
        .trace
        .borrow()
        .iter()
        .map(|e| match e {
            Event::Message(m, a) => (*m, *a),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        sent,
        [
            // The argument register keeps what was last put in it.
            (0x41, 0),
            (0x82, 1),
            (0x83, 0),
            (0x82, 1),
            (0x83, 0),
            (0x82, 4)
        ]
    );
}

#[test]
fn a_header_naming_a_table_outside_the_memory_is_refused() {
    let model = Model::new();
    let delay = |_| {};
    let mut c = Controller::new(&model, &delay);
    model.set_word(0x1_000c, SMC_RAM_END);
    assert_eq!(c.tables(), Err(Error::Header(SMC_RAM_END)));
}

/// With the real firmware (`$AMDGPU_SI_FIRMWARE_DIR`): it loads where its
/// header is, so the model's memory then holds the table addresses the
/// controller's firmware states.
#[test]
fn the_real_firmware_loads_and_names_its_tables_when_it_is_here() {
    let Ok(dir) = std::env::var("AMDGPU_SI_FIRMWARE_DIR") else {
        return;
    };
    let file = std::fs::read(std::format!("{dir}/{}", firmware::file::SMC)).unwrap();
    let image = firmware::Smc::parse(&file).unwrap();
    let model = Model::new();
    let delay = |_| {};
    let mut c = Controller::new(&model, &delay);
    c.load(&image);
    // The first and last words, byte for byte.
    let first: Vec<u32> = image.words().take(1).collect();
    assert_eq!(model.word(image.start), first[0]);
    let end = image.start + u32::try_from(image.len()).unwrap();
    assert_eq!(model.word(end - 4), image.words().last().unwrap());
    assert_eq!(model.word(end), 0);
    // Loading leaves it stopped, with the index no longer advancing.
    assert!(!c.is_running());
    assert_eq!(c.read(image.start), Ok(first[0]));
    assert_eq!(c.read(image.start), Ok(first[0]));
    assert_eq!(
        c.tables(),
        Ok(Tables {
            soft_registers: 0x1_de50,
            state: 0x1_ecf8,
            fan: 0x1_dd40,
            cac: 0x1_d178,
            memory_registers: 0x1_e7b4,
            memory_arbitration: 0x1_dd64,
            engine_pll: 0x1_df94,
            thermal_estimation: 0x1_dab8,
            platform_power: 0x1_dc20,
        })
    );
    c.start().unwrap();
    assert!(c.is_running());
}
