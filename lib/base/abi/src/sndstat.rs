// SPDX-License-Identifier: BSD-2-Clause
//! `/dev/sndstat` (`sys/sndstat.h`): the requests that read and extend the
//! list of sound devices as a packed `nvlist(9)`, and the names of the
//! name/value pairs in it.
//!
//! `struct sndstioc_nv_arg32` and the `SNDSTIOC_*32` requests exist in the
//! header only under `_KERNEL` and `COMPAT_FREEBSD32`, so `abi-check` cannot
//! hold them.
//!
//! Behavior reference: sys/sys/sndstat.h, sys/dev/sound/pcm/sndstat.c.

use core::mem::size_of;

use crate::ioctl::{IOC_IN, IOC_OUT, IOC_VOID, ioc_of};
use crate::layout::{Arches, ConstValue};

/// `struct sndstioc_nv_arg`: a buffer holding a packed `nvlist`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SndstiocNvArg {
    /// In: the buffer's size; out: the bytes filled.
    pub nbytes: usize,
    /// A user address.
    pub buf: u64,
}

/// `struct sndstioc_nv_arg32`: what a 32-bit process passes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SndstiocNvArg32 {
    pub nbytes: u32,
    pub buf: u32,
}

/// `SNDST_UNVLBUF_MAX`: the largest `nvlist` buffer a user may pass.
pub const SNDST_UNVLBUF_MAX: usize = 65536;

const _: () = assert!(size_of::<SndstiocNvArg32>() == 8);

const IOC_INOUT: u32 = IOC_IN | IOC_OUT;
const ARG: usize = size_of::<SndstiocNvArg>();
const ARG32: usize = size_of::<SndstiocNvArg32>();

pub const SNDSTIOC_REFRESH_DEVS: u32 = ioc_of(IOC_VOID, b'D', 100, 0);
pub const SNDSTIOC_GET_DEVS: u32 = ioc_of(IOC_INOUT, b'D', 101, ARG);
pub const SNDSTIOC_ADD_USER_DEVS: u32 = ioc_of(IOC_INOUT, b'D', 102, ARG);
pub const SNDSTIOC_FLUSH_USER_DEVS: u32 = ioc_of(IOC_VOID, b'D', 103, 0);
/// `SNDSTIOC_GET_DEVS32`: `_IOC_NEWTYPE` with the 32-bit structure.
pub const SNDSTIOC_GET_DEVS32: u32 = ioc_of(IOC_INOUT, b'D', 101, ARG32);
/// `SNDSTIOC_ADD_USER_DEVS32`.
pub const SNDSTIOC_ADD_USER_DEVS32: u32 = ioc_of(IOC_INOUT, b'D', 102, ARG32);

// The names of the name/value pairs, as `SNDST_*` define them.

pub const SNDST_DSPS: &str = "dsps";
pub const SNDST_DSPS_FROM_USER: &str = "from_user";
pub const SNDST_DSPS_PCHAN: &str = "pchan";
pub const SNDST_DSPS_RCHAN: &str = "rchan";
pub const SNDST_DSPS_NAMEUNIT: &str = "nameunit";
pub const SNDST_DSPS_DEVNODE: &str = "devnode";
pub const SNDST_DSPS_DESC: &str = "desc";
pub const SNDST_DSPS_PROVIDER: &str = "provider";
pub const SNDST_DSPS_PROVIDER_INFO: &str = "provider_info";
pub const SNDST_DSPS_INFO_PLAY: &str = "info_play";
pub const SNDST_DSPS_INFO_REC: &str = "info_rec";
pub const SNDST_DSPS_INFO_MIN_RATE: &str = "min_rate";
pub const SNDST_DSPS_INFO_MAX_RATE: &str = "max_rate";
pub const SNDST_DSPS_INFO_FORMATS: &str = "formats";
pub const SNDST_DSPS_INFO_MIN_CHN: &str = "min_chn";
pub const SNDST_DSPS_INFO_MAX_CHN: &str = "max_chn";
pub const SNDST_DSPS_SOUND4_PROVIDER: &str = "sound(4)";
pub const SNDST_DSPS_SOUND4_UNIT: &str = "unit";
pub const SNDST_DSPS_SOUND4_STATUS: &str = "status";
pub const SNDST_DSPS_SOUND4_BITPERFECT: &str = "bitperfect";
pub const SNDST_DSPS_SOUND4_PVCHAN: &str = "pvchan";
pub const SNDST_DSPS_SOUND4_PVCHANRATE: &str = "pvchanrate";
pub const SNDST_DSPS_SOUND4_PVCHANFORMAT: &str = "pvchanformat";
pub const SNDST_DSPS_SOUND4_RVCHAN: &str = "rvchan";
pub const SNDST_DSPS_SOUND4_RVCHANRATE: &str = "rvchanrate";
pub const SNDST_DSPS_SOUND4_RVCHANFORMAT: &str = "rvchanformat";
pub const SNDST_DSPS_SOUND4_CHAN_INFO: &str = "channel_info";
pub const SNDST_DSPS_SOUND4_CHAN_NAME: &str = "name";
pub const SNDST_DSPS_SOUND4_CHAN_PARENTCHAN: &str = "parentchan";
pub const SNDST_DSPS_SOUND4_CHAN_UNIT: &str = "unit";
pub const SNDST_DSPS_SOUND4_CHAN_CAPS: &str = "caps";
pub const SNDST_DSPS_SOUND4_CHAN_LATENCY: &str = "latency";
pub const SNDST_DSPS_SOUND4_CHAN_RATE: &str = "rate";
pub const SNDST_DSPS_SOUND4_CHAN_FORMAT: &str = "format";
pub const SNDST_DSPS_SOUND4_CHAN_PID: &str = "pid";
pub const SNDST_DSPS_SOUND4_CHAN_COMM: &str = "comm";
pub const SNDST_DSPS_SOUND4_CHAN_INTR: &str = "interrupts";
pub const SNDST_DSPS_SOUND4_CHAN_FEEDCNT: &str = "feedcount";
pub const SNDST_DSPS_SOUND4_CHAN_XRUNS: &str = "xruns";
pub const SNDST_DSPS_SOUND4_CHAN_LEFTVOL: &str = "left_volume";
pub const SNDST_DSPS_SOUND4_CHAN_RIGHTVOL: &str = "right_volume";
pub const SNDST_DSPS_SOUND4_CHAN_HWBUF_FORMAT: &str = "hwbuf_format";
pub const SNDST_DSPS_SOUND4_CHAN_HWBUF_RATE: &str = "hwbuf_rate";
pub const SNDST_DSPS_SOUND4_CHAN_HWBUF_SIZE: &str = "hwbuf_size";
pub const SNDST_DSPS_SOUND4_CHAN_HWBUF_BLKSZ: &str = "hwbuf_blksz";
pub const SNDST_DSPS_SOUND4_CHAN_HWBUF_BLKCNT: &str = "hwbuf_blkcnt";
pub const SNDST_DSPS_SOUND4_CHAN_HWBUF_FREE: &str = "hwbuf_free";
pub const SNDST_DSPS_SOUND4_CHAN_HWBUF_READY: &str = "hwbuf_ready";
pub const SNDST_DSPS_SOUND4_CHAN_SWBUF_FORMAT: &str = "swbuf_format";
pub const SNDST_DSPS_SOUND4_CHAN_SWBUF_RATE: &str = "swbuf_rate";
pub const SNDST_DSPS_SOUND4_CHAN_SWBUF_SIZE: &str = "swbuf_size";
pub const SNDST_DSPS_SOUND4_CHAN_SWBUF_BLKSZ: &str = "swbuf_blksz";
pub const SNDST_DSPS_SOUND4_CHAN_SWBUF_BLKCNT: &str = "swbuf_blkcnt";
pub const SNDST_DSPS_SOUND4_CHAN_SWBUF_FREE: &str = "swbuf_free";
pub const SNDST_DSPS_SOUND4_CHAN_SWBUF_READY: &str = "swbuf_ready";
pub const SNDST_DSPS_SOUND4_CHAN_FEEDERCHAIN: &str = "feederchain";

const fn c(c_name: &'static str, value: i64) -> ConstValue {
    ConstValue {
        c_name,
        header: "sys/sndstat.h",
        value,
        arches: Arches::All,
    }
}

pub(crate) const CONSTANTS: &[ConstValue] = &[
    c("SNDST_UNVLBUF_MAX", SNDST_UNVLBUF_MAX as i64),
    c("SNDSTIOC_REFRESH_DEVS", SNDSTIOC_REFRESH_DEVS as i64),
    c("SNDSTIOC_GET_DEVS", SNDSTIOC_GET_DEVS as i64),
    c("SNDSTIOC_ADD_USER_DEVS", SNDSTIOC_ADD_USER_DEVS as i64),
    c("SNDSTIOC_FLUSH_USER_DEVS", SNDSTIOC_FLUSH_USER_DEVS as i64),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        // `_IO('D', 100)` and `_IOWR('D', 101, struct sndstioc_nv_arg)`.
        assert_eq!(SNDSTIOC_REFRESH_DEVS, 0x2000_4464);
        assert_eq!(SNDSTIOC_GET_DEVS, 0xc010_4465);
        assert_eq!(SNDSTIOC_ADD_USER_DEVS, 0xc010_4466);
        assert_eq!(SNDSTIOC_FLUSH_USER_DEVS, 0x2000_4467);
        assert_eq!(SNDSTIOC_GET_DEVS32, 0xc008_4465);
        assert_eq!(SNDSTIOC_ADD_USER_DEVS32, 0xc008_4466);
    }

    #[test]
    fn argument_sizes() {
        assert_eq!(size_of::<SndstiocNvArg>(), 16);
        assert_eq!(size_of::<SndstiocNvArg32>(), 8);
    }

    #[test]
    fn names() {
        assert_eq!(SNDST_DSPS, "dsps");
        assert_eq!(SNDST_DSPS_SOUND4_PROVIDER, "sound(4)");
        assert_eq!(SNDST_DSPS_SOUND4_CHAN_FEEDERCHAIN, "feederchain");
    }
}
