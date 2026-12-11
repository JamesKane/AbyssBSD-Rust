// SPDX-License-Identifier: BSD-2-Clause
//! Signal processing for the sound engine (docs/AUDIO.md §4.6): sample formats, the channel matrix,
//! volume, mixing and rate conversion. Pure functions over slices, no `unsafe`.
//!
//! Every stage works on interleaved frames of signed 32-bit full-scale samples (`i32::MIN..=i32::MAX`
//! stands for -1.0 up to just under +1.0). [`format`] converts to and from the byte formats,
//! [`matrix`] changes the channel count, [`volume`] scales, [`mix`] adds streams, [`rate`] changes the
//! sampling rate, and [`pipeline`] chains the stages on byte slices.
//!
//! No function here panics, whatever the lengths of its slices: each one works on as many whole
//! frames as fit in all of its arguments and reports how many that was.

#![no_std]
#![forbid(unsafe_code)]
// Sample arithmetic narrows and reinterprets on purpose; every such cast is preceded by a clamp or a
// mask that makes it exact, and the round-trip tests check the result.
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod format;
pub mod matrix;
pub mod mix;
pub mod pipeline;
pub mod rate;
pub mod volume;

/// The most channels any stage accepts (FreeBSD's `SND_CHN_MAX`).
pub const MAX_CHANNELS: u8 = 8;

#[cfg(test)]
pub(crate) mod testutil {
    /// A tiny deterministic generator (xorshift64*), so property-style tests need no crates.
    #[derive(Debug)]
    pub(crate) struct Rng(pub(crate) u64);

    impl Rng {
        pub(crate) fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        pub(crate) fn i32(&mut self) -> i32 {
            (self.next() >> 32) as i32
        }
        pub(crate) fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }
}
