// SPDX-License-Identifier: BSD-2-Clause
//! A device's mixer: the controls its hardware offers, as FreeBSD's `mixer(4)` keeps them.
//!
//! Levels are percentages, 0 to 100, left and right. A control the device does not have answers
//! `ENXIO` as FreeBSD's does. Behavior reference: sys/dev/sound/pcm/mixer.c.

use abi::errno::Errno;

/// `SOUND_MIXER_NRDEVICES`.
pub const NRDEVICES: usize = 25;

/// Device indices (`SOUND_MIXER_*`).
pub mod dev {
    pub const VOLUME: usize = 0;
    pub const PCM: usize = 4;
    pub const RECLEV: usize = 11;
}

/// One control: its level, and whether it is muted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Level {
    pub left: u8,
    pub right: u8,
}

impl Level {
    /// The two levels as the request encodes them: left in the low byte, right in the next.
    #[must_use]
    pub fn encode(self) -> u32 {
        u32::from(self.left) | u32::from(self.right) << 8
    }

    /// The level a request asks for, each side clamped to 100.
    #[must_use]
    pub fn decode(v: u32) -> Self {
        Self {
            left: ((v & 0xff).min(100)) as u8,
            right: (((v >> 8) & 0xff).min(100)) as u8,
        }
    }
}

/// What the hardware offers: which controls, which are stereo, which can record.
#[derive(Clone, Copy, Debug)]
pub struct MixerSpec {
    pub devmask: u32,
    pub recmask: u32,
    pub stereodevs: u32,
    /// `SOUND_MIXER_READ_CAPS`.
    pub caps: u32,
    /// Whether more than one source may record at once (`SOUND_CAP_EXCL_INPUT` absent).
    pub multiple_sources: bool,
    /// The sources recording from the start.
    pub recsrc: u32,
    /// Initial level of every control.
    pub initial: u8,
}

opaque_debug!(Mixer);

/// The state of a mixer.
pub struct Mixer {
    spec: MixerSpec,
    levels: [Level; NRDEVICES],
    mute: u32,
    recsrc: u32,
    /// Counts changes (`modify_counter`).
    pub modify_counter: u32,
}

impl Mixer {
    /// A mixer with `spec`'s controls at their initial levels.
    #[must_use]
    pub fn new(spec: MixerSpec) -> Self {
        let mut levels = [Level::default(); NRDEVICES];
        for (i, l) in levels.iter_mut().enumerate() {
            if spec.devmask & (1 << i) != 0 {
                *l = Level {
                    left: spec.initial,
                    right: spec.initial,
                };
            }
        }
        Self {
            recsrc: spec.recsrc,
            spec,
            levels,
            mute: 0,
            modify_counter: 0,
        }
    }

    /// Controls the device has.
    #[must_use]
    pub fn devmask(&self) -> u32 {
        self.spec.devmask
    }

    /// Sources that can record.
    #[must_use]
    pub fn recmask(&self) -> u32 {
        self.spec.recmask
    }

    /// Stereo controls.
    #[must_use]
    pub fn stereodevs(&self) -> u32 {
        self.spec.stereodevs
    }

    /// Capability bits.
    #[must_use]
    pub fn caps(&self) -> u32 {
        self.spec.caps
    }

    /// Whether `dev` is a control this device has.
    #[must_use]
    pub fn has(&self, dev: usize) -> bool {
        dev < NRDEVICES && self.spec.devmask & (1 << dev) != 0
    }

    /// The level of `dev`.
    ///
    /// # Errors
    ///
    /// `ENXIO` for a control the device lacks.
    pub fn get(&self, dev: usize) -> Result<Level, Errno> {
        if self.has(dev) {
            Ok(self.levels[dev])
        } else {
            Err(Errno::ENXIO)
        }
    }

    /// Sets the level of `dev`, returning what it now is (a mono control has one level for both
    /// sides, the left's).
    ///
    /// # Errors
    ///
    /// `ENXIO` for a control the device lacks.
    pub fn set(&mut self, dev: usize, level: Level) -> Result<Level, Errno> {
        if !self.has(dev) {
            return Err(Errno::ENXIO);
        }
        let mut l = level;
        if self.spec.stereodevs & (1 << dev) == 0 {
            l.right = l.left;
        }
        self.levels[dev] = l;
        self.modify_counter = self.modify_counter.wrapping_add(1);
        Ok(l)
    }

    /// The muted controls.
    #[must_use]
    pub fn mute(&self) -> u32 {
        self.mute
    }

    /// Mutes exactly the controls in `mask` that exist.
    pub fn set_mute(&mut self, mask: u32) -> u32 {
        self.mute = mask & self.spec.devmask;
        self.modify_counter = self.modify_counter.wrapping_add(1);
        self.mute
    }

    /// The sources recording.
    #[must_use]
    pub fn recsrc(&self) -> u32 {
        self.recsrc
    }

    /// Selects the recording sources: those of `mask` that can record; with no valid bit, the
    /// current ones stay. Without multiple sources the lowest bit alone is kept.
    pub fn set_recsrc(&mut self, mask: u32) -> u32 {
        let mut m = mask & self.spec.recmask;
        if m != 0 {
            if !self.spec.multiple_sources {
                m &= m.wrapping_neg();
            }
            self.recsrc = m;
        }
        self.modify_counter = self.modify_counter.wrapping_add(1);
        self.recsrc
    }

    /// The level that applies to playback of programs' streams: `pcm`, less the mute.
    #[must_use]
    pub fn pcm_level(&self) -> Level {
        if self.mute & (1 << dev::PCM) != 0 {
            Level::default()
        } else {
            self.levels[dev::PCM]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> MixerSpec {
        MixerSpec {
            devmask: 0x811,
            recmask: 0x800,
            stereodevs: 0x811,
            caps: 0x811,
            multiple_sources: false,
            recsrc: 0x800,
            initial: 75,
        }
    }

    #[test]
    fn starts_at_the_initial_level() {
        let m = Mixer::new(spec());
        assert_eq!(m.get(0).unwrap().encode(), 0x4b4b);
        assert_eq!(m.get(1), Err(Errno::ENXIO));
        assert_eq!(m.get(31), Err(Errno::ENXIO));
    }

    #[test]
    fn clamps_to_one_hundred() {
        let mut m = Mixer::new(spec());
        assert_eq!(m.set(0, Level::decode(0xffff)).unwrap().encode(), 0x6464);
    }

    #[test]
    fn recsrc_keeps_the_valid_bits() {
        let mut m = Mixer::new(spec());
        assert_eq!(m.set_recsrc(0), 0x800);
        assert_eq!(m.set_recsrc(0x80), 0x800);
        assert_eq!(m.set_recsrc(1), 0x800);
    }

    #[test]
    fn mute_only_what_exists() {
        let mut m = Mixer::new(spec());
        assert_eq!(m.set_mute(0x10), 0x10);
        assert_eq!(m.set_mute(0x1000_0002), 0);
    }
}
