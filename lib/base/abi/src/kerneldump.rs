// SPDX-License-Identifier: BSD-2-Clause
//! Kernel dumps (`sys/disk.h`, `sys/kerneldump.h`): the argument of `DIOCSKERNELDUMP`, which
//! `dumpon(8)` passes, and the header `savecore(8)` reads at the end of the dump device.

use crate::net::IFNAMSIZ;

/// `KDA_REMOVE`: remove one configuration.
pub const KDA_REMOVE: u8 = u8::MAX;
/// `KDA_REMOVE_ALL`: remove every configuration.
pub const KDA_REMOVE_ALL: u8 = u8::MAX - 1;
/// `KDA_REMOVE_DEV`: remove every configuration of the device.
pub const KDA_REMOVE_DEV: u8 = u8::MAX - 2;
/// `KDA_APPEND`: add after the others.
pub const KDA_APPEND: u8 = u8::MAX - 3;

/// `KERNELDUMP_COMP_NONE`.
pub const KERNELDUMP_COMP_NONE: u8 = 0;
/// `KERNELDUMP_ENC_NONE`.
pub const KERNELDUMP_ENC_NONE: u8 = 0;
/// `KERNELDUMP_KEY_MAX_SIZE`.
pub const KERNELDUMP_KEY_MAX_SIZE: usize = 64;

/// `struct diocskerneldump_arg`. The encrypted key is a user pointer, kept as a number: nothing
/// here follows it.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiocsKernelDumpArg {
    pub kda_index: u8,
    pub kda_compression: u8,
    pub kda_encryption: u8,
    pub kda_key: [u8; KERNELDUMP_KEY_MAX_SIZE],
    pub kda_encryptedkeysize: u32,
    pub kda_encryptedkey: u64,
    pub kda_iface: [u8; IFNAMSIZ],
    /// `union kd_ip` (an `in6_addr` is the larger).
    pub kda_server: [u8; 16],
    pub kda_client: [u8; 16],
    pub kda_gateway: [u8; 16],
    pub kda_af: u8,
}

/// `sizeof(struct diocskerneldump_arg)`.
pub const DIOCSKERNELDUMP_ARG_SIZE: usize = 152;

impl DiocsKernelDumpArg {
    /// Reads the argument out of the request's buffer; `None` if it is not one structure long.
    #[must_use]
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() != DIOCSKERNELDUMP_ARG_SIZE {
            return None;
        }
        let arr = |o: usize| -> [u8; 16] { b[o..o + 16].try_into().unwrap_or([0; 16]) };
        Some(Self {
            kda_index: b[0],
            kda_compression: b[1],
            kda_encryption: b[2],
            kda_key: b[3..3 + KERNELDUMP_KEY_MAX_SIZE].try_into().ok()?,
            kda_encryptedkeysize: u32::from_ne_bytes(b[68..72].try_into().ok()?),
            kda_encryptedkey: u64::from_ne_bytes(b[72..80].try_into().ok()?),
            kda_iface: b[80..96].try_into().ok()?,
            kda_server: arr(96),
            kda_client: arr(112),
            kda_gateway: arr(128),
            kda_af: b[144],
        })
    }
}

/// `struct kerneldumpheader`: one 512-byte block at each end of a dump. Its numbers are
/// big-endian (`htod32`); the layout is checked here, the encoding is `textdump`'s.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelDumpHeader {
    pub magic: [u8; 20],
    pub architecture: [u8; 12],
    pub version: u32,
    pub architectureversion: u32,
    pub dumplength: u64,
    pub dumptime: u64,
    pub dumpkeysize: u32,
    pub blocksize: u32,
    pub hostname: [u8; 64],
    pub versionstring: [u8; 192],
    pub panicstring: [u8; 175],
    pub compression: u8,
    pub dumpextent: u64,
    pub unused: [u8; 4],
    pub parity: u32,
}

const _: () = assert!(size_of::<DiocsKernelDumpArg>() == DIOCSKERNELDUMP_ARG_SIZE);
const _: () = assert!(size_of::<KernelDumpHeader>() == 512);

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::offset_of;

    #[test]
    fn the_argument_parses_from_its_bytes() {
        assert_eq!(offset_of!(DiocsKernelDumpArg, kda_encryptedkeysize), 68);
        assert_eq!(offset_of!(DiocsKernelDumpArg, kda_encryptedkey), 72);
        assert_eq!(offset_of!(DiocsKernelDumpArg, kda_iface), 80);
        assert_eq!(offset_of!(DiocsKernelDumpArg, kda_af), 144);
        let mut b = [0u8; DIOCSKERNELDUMP_ARG_SIZE];
        b[0] = KDA_APPEND;
        b[2] = 3;
        b[68..72].copy_from_slice(&7u32.to_ne_bytes());
        b[72..80].copy_from_slice(&0xdead_beef_u64.to_ne_bytes());
        let a = DiocsKernelDumpArg::parse(&b).unwrap();
        assert_eq!(a.kda_index, KDA_APPEND);
        assert_eq!(a.kda_encryption, 3);
        assert_eq!(a.kda_encryptedkeysize, 7);
        assert_eq!(a.kda_encryptedkey, 0xdead_beef);
        assert!(DiocsKernelDumpArg::parse(&b[..151]).is_none());
    }
}
