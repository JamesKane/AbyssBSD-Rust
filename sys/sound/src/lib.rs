// SPDX-License-Identifier: BSD-2-Clause
//! The sound engine (docs/AUDIO.md §4): devices, their mixers, and the channels programs open on
//! them, as FreeBSD's `sound(4)` presents them. Pure of the kernel, so the host tests run it with a
//! driver that calls [`pcm::Pcm::cycle`] by hand.

#![no_std]
#![forbid(unsafe_code)]
// The requests carry C `int`s that are sizes, masks and counts: the casts between them are the
// interface's, each checked by a host test against a recorded FreeBSD result.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]

extern crate alloc;

/// A `Debug` that names the type: its state is behind locks and trait objects.
macro_rules! opaque_debug {
    ($($t:ty),+) => {$(
        impl core::fmt::Debug for $t {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(stringify!($t))
            }
        }
    )+};
}

#[cfg(test)]
extern crate std;

pub mod dsp;
pub mod ioctl;
pub mod mixer;
pub mod native;
pub mod pcm;
pub mod registry;
pub mod ring;

pub use dsp::Dsp;
pub use pcm::{HwSpec, MixerHook, Pcm, PcmConfig, Waker};

#[cfg(test)]
mod tests;
