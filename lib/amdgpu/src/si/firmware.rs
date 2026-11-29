// SPDX-License-Identifier: MIT
// Copyright 2011 Advanced Micro Devices, Inc.
// Copyright 2012 Advanced Micro Devices, Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2014 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! Tahiti's firmware files. Southern Islands has no security processor: the
//! driver loads each engine's image itself, through that engine's registers.
//! The files are AMD's and are not in this repository; every offset and size
//! in them is untrusted and checked.
//!
//! All use the common container of the later chips ([`crate::gcfw`] reads its
//! header), each with a few words of its own after it. The containers' CRC
//! field is not a CRC-32 of the image, and the reference does not check it.

use crate::gcfw;

/// The files the Mac Pro's D700s load, as `drm-kmod` loaded them on the
/// machine. (A board whose memory reports type `0x58` takes `si58_mc.bin` in
/// place of the memory controller's, and some later parts a `_k` file for the
/// system management controller; these GPUs took neither.)
pub mod file {
    pub const PFP: &str = "tahiti_pfp.bin";
    pub const ME: &str = "tahiti_me.bin";
    pub const CE: &str = "tahiti_ce.bin";
    pub const RLC: &str = "tahiti_rlc.bin";
    pub const MC: &str = "tahiti_mc.bin";
    pub const SMC: &str = "tahiti_smc.bin";
}

/// The end of the system management controller's memory.
pub const SMC_RAM_END: u32 = 0x2_0000;

/// Why a file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The container is not sound.
    Container(gcfw::Error),
    /// A header version this does not read.
    Version,
    /// A part is not a whole number of words, or lies outside the file or
    /// the memory it loads into.
    Range,
}

fn le32(file: &[u8], at: usize) -> Result<u32, Error> {
    let w = file.get(at..at + 4).ok_or(Error::Range)?;
    Ok(u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
}

/// The 32-bit little-endian words of `bytes`, whose length is a multiple of
/// four.
fn words(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
}

/// An engine's image: what every file has.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    /// The firmware's version, which userspace may ask for.
    pub version: u32,
    code: &'a [u8],
}

impl<'a> Image<'a> {
    /// Reads a file with a version 1 header: the command processor's three
    /// and the run list controller's.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn parse(file: &'a [u8]) -> Result<Self, Error> {
        let h = gcfw::header(file, true).map_err(Error::Container)?;
        if h.major != 1 {
            return Err(Error::Version);
        }
        if h.payload.is_empty() || !h.payload.len().is_multiple_of(4) {
            return Err(Error::Range);
        }
        Ok(Self {
            version: le32(file, 0x10)?,
            code: h.payload,
        })
    }

    /// The image's words, in the order they are written to the engine.
    pub fn words(&self) -> impl Iterator<Item = u32> + 'a {
        words(self.code)
    }

    /// How many words.
    #[must_use]
    pub fn len(&self) -> usize {
        self.code.len() / 4
    }

    /// Whether there are none; [`Image::parse`] refuses that.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.code.is_empty()
    }
}

/// The memory controller's file: its image, and register settings that are
/// written first.
#[derive(Clone, Copy, Debug)]
pub struct MemoryController<'a> {
    pub image: Image<'a>,
    registers: &'a [u8],
}

impl<'a> MemoryController<'a> {
    /// Reads the file.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn parse(file: &'a [u8]) -> Result<Self, Error> {
        let image = Image::parse(file)?;
        // After the common header: the register settings' size in bytes
        // (the reference's header calls it words, and its loader divides by
        // 8 for the number of pairs) and offset.
        let size = usize::try_from(le32(file, 0x20)?).map_err(|_| Error::Range)?;
        let at = usize::try_from(le32(file, 0x24)?).map_err(|_| Error::Range)?;
        let registers = at
            .checked_add(size)
            .and_then(|end| file.get(at..end))
            .filter(|r| r.len().is_multiple_of(8))
            .ok_or(Error::Range)?;
        Ok(Self { image, registers })
    }

    /// The settings: (index, value) pairs for the sequencer's debug
    /// registers.
    pub fn settings(&self) -> impl Iterator<Item = (u32, u32)> + 'a {
        self.registers.as_chunks::<8>().0.iter().map(|p| {
            (
                u32::from_le_bytes([p[0], p[1], p[2], p[3]]),
                u32::from_le_bytes([p[4], p[5], p[6], p[7]]),
            )
        })
    }
}

/// The system management controller's file: its image and where in the
/// controller's memory it goes.
#[derive(Clone, Copy, Debug)]
pub struct Smc<'a> {
    pub version: u32,
    pub start: u32,
    bytes: &'a [u8],
}

impl<'a> Smc<'a> {
    /// Reads the file. The image must be whole words that end inside the
    /// controller's memory (the reference passes that limit to its loader,
    /// which does not check it).
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn parse(file: &'a [u8]) -> Result<Self, Error> {
        let image = Image::parse(file)?;
        let start = le32(file, 0x20)?;
        let length = u32::try_from(image.code.len()).map_err(|_| Error::Range)?;
        let end = start.checked_add(length).ok_or(Error::Range)?;
        if !start.is_multiple_of(4) || end > SMC_RAM_END {
            return Err(Error::Range);
        }
        Ok(Self {
            version: image.version,
            start,
            bytes: image.code,
        })
    }

    /// The words as the controller takes them: it is big-endian.
    pub fn words(&self) -> impl Iterator<Item = u32> + 'a {
        self.bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_be_bytes(*w))
    }

    /// The image's length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether there is no image; [`Smc::parse`] refuses that.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn put(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// A version 1 file: a 0x40-byte header area, `registers`, then `code`.
    fn file(extra: [u32; 2], registers: &[u8], code: &[u8]) -> Vec<u8> {
        let mut f = alloc::vec![0u8; 0x40];
        f.extend_from_slice(registers);
        let at = u32::try_from(f.len()).unwrap();
        f.extend_from_slice(code);
        let size = u32::try_from(f.len()).unwrap();
        put(&mut f, 0, size);
        put(&mut f, 4, 0x28);
        f[8..10].copy_from_slice(&1u16.to_le_bytes());
        put(&mut f, 0x10, 0x54);
        put(&mut f, 0x14, u32::try_from(code.len()).unwrap());
        put(&mut f, 0x18, at);
        put(&mut f, 0x20, extra[0]);
        put(&mut f, 0x24, extra[1]);
        f
    }

    #[test]
    fn an_engine_file_gives_its_version_and_words() {
        let f = file([0, 0], &[], &[1, 0, 0, 0, 2, 0, 0, 0]);
        let i = Image::parse(&f).unwrap();
        assert_eq!(i.version, 0x54);
        assert_eq!(i.words().collect::<Vec<_>>(), [1, 2]);
        let mut other = f.clone();
        other[8] = 2;
        assert_eq!(Image::parse(&other).unwrap_err(), Error::Version);
        let odd = file([0, 0], &[], &[1, 0, 0]);
        assert_eq!(Image::parse(&odd).unwrap_err(), Error::Range);
        assert!(matches!(
            Image::parse(&f[..f.len() - 1]),
            Err(Error::Container(_))
        ));
    }

    #[test]
    fn the_memory_controllers_settings_are_pairs_inside_the_file() {
        let mut pairs = Vec::new();
        for w in [3u32, 30, 4, 40] {
            pairs.extend_from_slice(&w.to_le_bytes());
        }
        let f = file([16, 0x40], &pairs, &[0; 4]);
        let m = MemoryController::parse(&f).unwrap();
        assert_eq!(m.settings().collect::<Vec<_>>(), [(3, 30), (4, 40)]);
        for (size, at) in [(12, 0x40), (16, 0x1000), (u32::MAX, 0x40)] {
            let f = file([size, at], &pairs, &[0; 4]);
            assert_eq!(MemoryController::parse(&f).unwrap_err(), Error::Range);
        }
    }

    #[test]
    fn the_controllers_image_is_big_endian_and_ends_inside_its_memory() {
        let f = file([0x1_0000, 0], &[], &[0x12, 0x34, 0x56, 0x78]);
        let s = Smc::parse(&f).unwrap();
        assert_eq!(s.start, 0x1_0000);
        assert_eq!(s.words().collect::<Vec<_>>(), [0x1234_5678]);
        for start in [SMC_RAM_END, 2, u32::MAX - 3] {
            let f = file([start, 0], &[], &[0; 4]);
            assert_eq!(Smc::parse(&f).unwrap_err(), Error::Range);
        }
    }

    /// With the vendor's files at `$AMDGPU_SI_FIRMWARE_DIR` (the fork
    /// project's `firmware/amdgpukmsfw-files`): skipped without them.
    #[test]
    fn the_real_tahiti_files_parse_when_they_are_here() {
        let Ok(dir) = std::env::var("AMDGPU_SI_FIRMWARE_DIR") else {
            return;
        };
        let read = |n: &str| std::fs::read(std::format!("{dir}/{n}")).unwrap();
        for (name, count) in [
            (file::PFP, 2144),
            (file::ME, 2144),
            (file::CE, 2144),
            (file::RLC, 2048),
        ] {
            let f = read(name);
            assert_eq!(Image::parse(&f).unwrap().len(), count, "{name}");
        }
        let f = read(file::MC);
        let m = MemoryController::parse(&f).unwrap();
        assert_eq!((m.image.len(), m.settings().count()), (7808, 36));
        let f = read(file::SMC);
        let s = Smc::parse(&f).unwrap();
        assert_eq!((s.start, s.len()), (0x1_0000, 63_676));
    }
}
