// SPDX-License-Identifier: MIT
// Copyright (C) 2016 Advanced Micro Devices, Inc.
// Copyright 2021 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! What the display controllers are scanning out, found by reading them
//! alone: which are on, and the first one's vertical blank in time, which
//! decides whether the memory's clock may change under the picture.
//!
//! The reference takes the blank from the mode it set
//! (`amdgpu_dpm_get_vblank_time`: the blank lines' pixels over the pixel
//! clock). Nothing here set the mode, and the pixel clock is in no register
//! of the display controller, so the frames are timed instead, and the blank
//! is its share of a frame: blank lines over all lines.
//!
//! A blank that cannot be measured soundly is reported as 0, which the policy
//! treats as too short to change the memory's clock in: every level then runs
//! the top memory clock, so that it does not change while the picture shows.
//! Switching to those levels still raises it once, from the clock it has.

use super::dpm::Heads;
use super::survey::DISPLAY_OFFSETS;
use crate::regs::Window;

/// Dword indices in the first controller; the others are at
/// [`DISPLAY_OFFSETS`] from these.
mod reg {
    pub(super) const CONTROL: u32 = 0x1b9c;
    pub(super) const VERTICAL_TOTAL: u32 = 0x1b87;
    pub(super) const VERTICAL_BLANK: u32 = 0x1b8d;
    pub(super) const FRAME_COUNT: u32 = 0x1ba6;
}

/// The master enable, and what the controller says it is doing.
const ON: u32 = (1 << 0) | (1 << 16);
/// A vertical timing field.
const LINES: u32 = 0x1fff;
const FRAMES: u32 = 0x00ff_ffff;

/// The frames timed in each of the two measurements.
const TIMED: u32 = 8;
/// A frame lasts between these, in microseconds (240 and 20 a second).
const SHORTEST_FRAME_US: u64 = 4_166;
const LONGEST_FRAME_US: u64 = 50_000;
/// How often the frame count is looked at, and for how long without a new
/// frame before giving up.
const POLL_US: u64 = 5;
const NO_FRAME_US: u64 = 200_000;

/// A register read as all ones: no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Silent;

/// The display controllers that are on, a bit each. Reads only.
///
/// # Errors
///
/// [`Silent`].
pub fn controllers(registers: &dyn Window) -> Result<u32, Silent> {
    let mut on = 0;
    for (i, offset) in DISPLAY_OFFSETS.into_iter().enumerate() {
        let control = registers.read32((reg::CONTROL + offset) as usize * 4);
        if control == u32::MAX {
            return Err(Silent);
        }
        if control & ON != 0 {
            on |= 1 << i;
        }
    }
    Ok(on)
}

/// What scans out: the controllers that are on and the first one's blank, 0
/// if it could not be measured. Reads only, and takes about a third of a
/// second at 60 frames a second. `now_us` is a clock that only goes forward.
///
/// # Errors
///
/// [`Silent`].
pub fn probe(
    registers: &dyn Window,
    delay_us: &dyn Fn(u64),
    now_us: &dyn Fn() -> u64,
) -> Result<Heads, Silent> {
    let on = controllers(registers)?;
    if on == 0 {
        return Ok(Heads::default());
    }
    let offset = DISPLAY_OFFSETS[on.trailing_zeros() as usize % DISPLAY_OFFSETS.len()];
    let timer = Timer {
        registers,
        delay_us,
        now_us,
        offset,
    };
    Ok(Heads {
        controllers: on,
        blank_us: timer.blank_us().unwrap_or(0),
    })
}

/// One controller's timing.
struct Timer<'a> {
    registers: &'a dyn Window,
    delay_us: &'a dyn Fn(u64),
    now_us: &'a dyn Fn() -> u64,
    offset: u32,
}

impl Timer<'_> {
    fn read(&self, register: u32) -> u32 {
        self.registers.read32((register + self.offset) as usize * 4)
    }

    /// The lines in a frame, and those of them in the blank.
    fn lines(&self) -> Option<(u64, u64)> {
        let total = (self.read(reg::VERTICAL_TOTAL) & LINES) + 1;
        let blank = self.read(reg::VERTICAL_BLANK);
        // The blank starts after the last line shown and ends where the next
        // picture does.
        let (start, end) = (blank & LINES, (blank >> 16) & LINES);
        let shown = start.checked_sub(end)?;
        let hidden = total.checked_sub(shown)?;
        (shown > 0 && hidden > 0).then_some((u64::from(total), u64::from(hidden)))
    }

    /// Waits for the frame count to change: the new count.
    fn next_frame(&self, last: u32) -> Option<u32> {
        let from = (self.now_us)();
        loop {
            let count = self.read(reg::FRAME_COUNT) & FRAMES;
            if count != last {
                return Some(count);
            }
            if (self.now_us)().saturating_sub(from) > NO_FRAME_US {
                return None;
            }
            (self.delay_us)(POLL_US);
        }
    }

    /// The time a run of frames takes, and how many they were.
    fn time_frames(&self) -> Option<(u64, u64)> {
        let first = self.next_frame(self.read(reg::FRAME_COUNT) & FRAMES)?;
        let began = (self.now_us)();
        let mut last = first;
        while last.wrapping_sub(first) & FRAMES < TIMED {
            last = self.next_frame(last)?;
        }
        let took = (self.now_us)().saturating_sub(began);
        let frames = u64::from(last.wrapping_sub(first) & FRAMES);
        let each = took / frames;
        (SHORTEST_FRAME_US..=LONGEST_FRAME_US)
            .contains(&each)
            .then_some((took, frames))
    }

    /// The blank in microseconds, rounded down, from the shorter of two
    /// measurements that agree to half of one per cent: a thread kept from
    /// looking at either end of a run would stretch or shrink it.
    fn blank_us(&self) -> Option<u32> {
        let (total, hidden) = self.lines()?;
        let measure = || {
            let (took, frames) = self.time_frames()?;
            Some(hidden * took / (frames * total))
        };
        let (a, b) = (measure()?, measure()?);
        let (low, high) = (a.min(b), a.max(b));
        if (high - low) * 200 > high {
            return None;
        }
        u32::try_from(low).ok()
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use std::collections::BTreeMap;

    use super::*;

    /// Display controllers whose frame count follows a clock that advances
    /// only as it is waited on.
    struct Scan {
        registers: BTreeMap<u32, u32>,
        now: Cell<u64>,
        /// A frame's length in nanoseconds; 0 for no frames.
        frame_ns: u64,
        /// Once, the clock jumps this far at the given look: a thread kept
        /// away.
        stall: Cell<Option<(u64, u64)>>,
        looks: Cell<u64>,
    }

    impl Window for Scan {
        fn read32(&self, offset: usize) -> u32 {
            let register = u32::try_from(offset / 4).unwrap();
            if register == reg::FRAME_COUNT + DISPLAY_OFFSETS[5] {
                let look = self.looks.replace(self.looks.get() + 1);
                if let Some((at, by)) = self.stall.get()
                    && look == at
                {
                    self.now.set(self.now.get() + by);
                    self.stall.set(None);
                }
                return (self.now.get() * 1000)
                    .checked_div(self.frame_ns)
                    .map_or(7, |n| u32::try_from(n).unwrap() & FRAMES);
            }
            *self.registers.get(&register).unwrap_or(&0)
        }
        fn write32(&self, offset: usize, _: u32) {
            panic!("the probe wrote {offset:#x}");
        }
    }

    /// The Mac's second GPU as the third capture's snapshot read it: the
    /// firmware's picture on controller 5, 2560 by 1440.
    fn mac(frame_ns: u64) -> Scan {
        let sixth = DISPLAY_OFFSETS[5];
        let registers = BTreeMap::from([
            (reg::CONTROL, 0x0040_0110),
            (reg::CONTROL + sixth, 0x1021_3001),
            (reg::VERTICAL_TOTAL + sixth, 0x5c8),
            (reg::VERTICAL_BLANK + sixth, 0x0026_05c6),
        ]);
        Scan {
            registers,
            now: Cell::new(0),
            frame_ns,
            stall: Cell::new(None),
            looks: Cell::new(0),
        }
    }

    fn run(scan: &Scan) -> Heads {
        let delay = |us| scan.now.set(scan.now.get() + us);
        let now = || scan.now.get();
        probe(scan, &delay, &now).unwrap()
    }

    /// 241.5 MHz over 2720 pixels by 1481 lines: 59.95 frames a second.
    const MAC_FRAME_NS: u64 = 2720 * 1481 * 10_000 / 2415;

    #[test]
    fn the_monitors_blank_is_the_references() {
        // The reference: 2720 pixels by 41 lines at 241,500 kHz, rounded
        // down.
        let reference: u32 = 2720 * 41 * 1000 / 241_500;
        assert_eq!(reference, 461);
        assert_eq!(
            run(&mac(MAC_FRAME_NS)),
            Heads {
                controllers: 1 << 5,
                blank_us: 461,
            }
        );
    }

    #[test]
    fn a_blank_that_cannot_be_trusted_is_none() {
        // No frames, frames too fast or too slow to be a display's.
        for frame_ns in [0, 2_000_000, 80_000_000] {
            assert_eq!(run(&mac(frame_ns)).blank_us, 0, "{frame_ns}");
        }
        // Lines that make no sense.
        let mut odd = mac(MAC_FRAME_NS);
        odd.registers
            .insert(reg::VERTICAL_BLANK + DISPLAY_OFFSETS[5], 0x05c6_0026);
        assert_eq!(run(&odd).blank_us, 0);
    }

    #[test]
    fn a_thread_kept_away_cannot_stretch_the_blank() {
        // 20 ms lost at different looks: the answer stays at or below the
        // true one, or there is none.
        let looks_a_frame = MAC_FRAME_NS / 1000 / POLL_US;
        for at in [1, looks_a_frame + 2, 9 * looks_a_frame, 12 * looks_a_frame] {
            let scan = mac(MAC_FRAME_NS);
            scan.stall.set(Some((at, 20_000)));
            let blank = run(&scan).blank_us;
            assert!(blank <= 461, "at {at}: {blank}");
        }
    }

    #[test]
    fn with_none_on_nothing_is_timed_and_silence_is_said() {
        let mut off = mac(0);
        off.registers
            .insert(reg::CONTROL + DISPLAY_OFFSETS[5], 0x0040_0310);
        assert_eq!(run(&off), Heads::default());
        assert_eq!(off.looks.get(), 0);
        off.registers.insert(reg::CONTROL, u32::MAX);
        assert_eq!(controllers(&off), Err(Silent));
    }
}
