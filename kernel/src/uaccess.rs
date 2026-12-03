// SPDX-License-Identifier: BSD-2-Clause
//! Kernel access to user memory.
//!
//! User addresses arrive as numbers and stay numbers: [`UserPtr`] and
//! [`copy_in`]/[`copy_out`] are the only ways to reach the memory behind
//! them, and every one is fallible. The bounds are checked here; the
//! mapping is checked by the MMU, with faults resolved by the VM or turned
//! into [`Fault`] by the copy routines' fixups (ARCHITECTURE.md §5.2).
//!
//! Behavior reference: copyin(9), copyinstr(9).

#![cfg_attr(not(feature = "ktest"), allow(dead_code))] // the syscalls (P4.2) use it

use alloc::vec::Vec;
use core::marker::PhantomData;
use core::mem::{MaybeUninit, size_of};

use crate::arch;
use crate::mm::space::USER_END;

/// A user address that could not be read or written (`EFAULT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fault;

impl From<Fault> for abi::errno::Errno {
    #[inline]
    fn from(_: Fault) -> Self {
        Self::EFAULT
    }
}

/// Types whose every bit pattern is a valid value and which have no
/// padding, so they can be copied in from, and out to, user memory.
///
/// # Safety
///
/// Implement only for such types: no padding bytes (they would leak kernel
/// memory on the way out), no invalid bit patterns (`bool`, enums,
/// references).
pub(crate) unsafe trait Plain: Copy {}

macro_rules! plain {
    ($($t:ty),*) => { $(
        // SAFETY: integers have neither padding nor invalid patterns.
        unsafe impl Plain for $t {}
    )* };
}
plain!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize);

// SAFETY: an array of plain elements has no padding between them.
unsafe impl<T: Plain, const N: usize> Plain for [T; N] {}
// SAFETY: integers and byte arrays; the tail pad is a field.
unsafe impl Plain for abi::ktls::TlsEnable {}
// SAFETY: integers and byte arrays, with no padding.
unsafe impl Plain for abi::memstat::UmaStreamHeader {}
// SAFETY: as above.
unsafe impl Plain for abi::memstat::UmaTypeHeader {}
// SAFETY: as above.
unsafe impl Plain for abi::memstat::MallocTypeStreamHeader {}
// SAFETY: as above.
unsafe impl Plain for abi::memstat::MallocTypeHeader {}
// SAFETY: as above.
unsafe impl Plain for abi::memstat::Sfstat {}
// SAFETY: integers and byte arrays; the alignment pads are fields.
unsafe impl Plain for abi::linker::KldFileStat {}
// SAFETY: as above.
unsafe impl Plain for abi::linker::ModuleStat {}
// SAFETY: as above.
unsafe impl Plain for abi::linker::ModuleStatV2 {}
// SAFETY: integers and byte arrays; every pad C leaves is a field, and the
// sizes are pinned to FreeBSD's (abi::pciio's asserts, abi-check).
unsafe impl Plain for abi::pciio::PciConf {}
// SAFETY: as above.
unsafe impl Plain for abi::pciio::PciMatchConf {}
// SAFETY: as above.
unsafe impl Plain for abi::pciio::PciConfIo {}
// SAFETY: as above.
unsafe impl Plain for abi::pciio::PciIo {}
// SAFETY: as above.
unsafe impl Plain for abi::pciio::PciBarIo {}
// SAFETY: as above.
unsafe impl Plain for abi::pciio::PciListVpdIo {}
// SAFETY: as above.
unsafe impl Plain for abi::pciio::PciBarMmap {}
// SAFETY: as above.
unsafe impl Plain for abi::pciio::PciBarIoreq {}

/// The bytes of a [`Plain`] value (for replies built in the kernel).
pub(crate) fn bytes_of<T: Plain>(v: &T) -> &[u8] {
    // SAFETY: a `Plain` value has no padding, so all its bytes are
    // initialized; the slice borrows `v` for its lifetime.
    unsafe { core::slice::from_raw_parts(core::ptr::from_ref(v).cast::<u8>(), size_of::<T>()) }
}

/// The bytes of a [`Plain`] value, to fill in place.
pub(crate) fn bytes_of_mut<T: Plain>(v: &mut T) -> &mut [u8] {
    // SAFETY: as for `bytes_of`; any bytes written are a valid `T` (it is
    // `Plain`), and the slice borrows `v` mutably for its lifetime.
    unsafe { core::slice::from_raw_parts_mut(core::ptr::from_mut(v).cast::<u8>(), size_of::<T>()) }
}

/// Whether `[addr, addr + len)` lies in the user half.
fn in_user(addr: u64, len: usize) -> bool {
    u64::try_from(len)
        .ok()
        .and_then(|l| addr.checked_add(l))
        .is_some_and(|end| end <= USER_END)
}

/// Copies `dst.len()` bytes from user address `src`.
pub(crate) fn copy_in(dst: &mut [u8], src: u64) -> Result<(), Fault> {
    // SAFETY: `dst` is writable for its length.
    unsafe { copy_in_raw(dst.as_mut_ptr(), dst.len(), src) }
}

/// Copies `len` bytes from user address `src` to `dst`, which need not be
/// initialized: every byte is written, or the copy fails.
///
/// # Safety
///
/// `dst` is writable for `len` bytes, and no Rust reference to them is
/// live meanwhile (the copy is assembly: bytes that a program changes
/// through its own mapping of them are the machine's business).
#[inline]
unsafe fn copy_in_raw(dst: *mut u8, len: usize, src: u64) -> Result<(), Fault> {
    if !in_user(src, len) {
        return Err(Fault);
    }
    // SAFETY: `dst` is writable for `len` bytes (the caller's contract),
    // and the user range was checked above.
    unsafe { arch::user::copy_from_user(dst, src, len) }.map_err(|_| Fault)
}

/// Copies `src` to user address `dst`.
pub(crate) fn copy_out(dst: u64, src: &[u8]) -> Result<(), Fault> {
    if !in_user(dst, src.len()) {
        return Err(Fault);
    }
    // SAFETY: `src` is readable for its length, and the user range was
    // checked above.
    unsafe { arch::user::copy_to_user(dst, src.as_ptr(), src.len()) }.map_err(|_| Fault)
}

/// Copies a page's bytes (which may be changing: no slice of them is
/// made) to user address `dst`.
pub(crate) fn copy_out_page(dst: u64, src: vm::object::PageBytes<'_>) -> Result<(), Fault> {
    if !in_user(dst, src.len()) {
        return Err(Fault);
    }
    // SAFETY: `src` is readable for its length (its type), and the user
    // range was checked above.
    unsafe { arch::user::copy_to_user(dst, src.as_ptr(), src.len()) }.map_err(|_| Fault)
}

/// Fills a page's bytes from user address `src`.
pub(crate) fn copy_in_page(dst: vm::object::PageBytes<'_>, src: u64) -> Result<(), Fault> {
    // SAFETY: `dst` is writable for its length (its type); others may
    // read or write the page meanwhile, as they may any page of a file.
    unsafe { copy_in_raw(dst.as_ptr(), dst.len(), src) }
}

/// Why [`copy_in_str`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StrError {
    /// The string runs into unreadable memory (`EFAULT`).
    Fault,
    /// No NUL within the buffer (`ENAMETOOLONG`).
    TooLong,
}

impl From<StrError> for abi::errno::Errno {
    #[inline]
    fn from(e: StrError) -> Self {
        match e {
            StrError::Fault => Self::EFAULT,
            StrError::TooLong => Self::ENAMETOOLONG,
        }
    }
}

/// The first NUL in `b`, looked for eight bytes at a time (a word with a
/// zero byte has a borrow into that byte's top bit; the lowest such bit
/// is the first zero, as nothing below it borrowed).
fn find_nul(b: &[u8]) -> Option<usize> {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    let (words, rest) = b.as_chunks::<8>();
    let mut at = 0;
    for w in words {
        let x = u64::from_le_bytes(*w);
        let zero = x.wrapping_sub(ONES) & !x & HIGHS;
        if zero != 0 {
            return Some(at + usize::try_from(zero.trailing_zeros() / 8).unwrap_or(0));
        }
        at += 8;
    }
    rest.iter().position(|&c| c == 0).map(|i| at + i)
}

/// Copies a NUL-terminated string from `src` into `buf`; returns its
/// length without the NUL. Reads a page at a time, so a string that ends
/// just before unmapped memory is not a fault.
pub(crate) fn copy_in_str(src: u64, buf: &mut [u8]) -> Result<usize, StrError> {
    // SAFETY: `MaybeUninit<u8>` has `u8`'s layout, and what is written
    // through the view is initialized bytes only.
    let buf = unsafe { &mut *(core::ptr::from_mut(buf) as *mut [core::mem::MaybeUninit<u8>]) };
    copy_in_str_uninit(src, buf)
}

/// [`copy_in_str`] into a buffer not set up first (FreeBSD's
/// `copyinstr` into `namei`'s uninitialized `cn_pnbuf`): on success the
/// first `len + 1` bytes are initialized, the string and its NUL.
#[inline]
pub(crate) fn copy_in_str_uninit(
    src: u64,
    buf: &mut [core::mem::MaybeUninit<u8>],
) -> Result<usize, StrError> {
    let page = vm::PAGE_SIZE;
    let mut done = 0;
    while done < buf.len() {
        let at = src.checked_add(done as u64).ok_or(StrError::Fault)?;
        let to_page = usize::try_from(page - at % page).unwrap_or(usize::MAX);
        let n = to_page.min(buf.len() - done);
        if !in_user(at, n) {
            return Err(StrError::Fault);
        }
        let piece = &mut buf[done..done + n];
        // SAFETY: `piece` is writable for `n` bytes, and the user range
        // was checked above.
        unsafe { arch::user::copy_from_user(piece.as_mut_ptr().cast::<u8>(), at, n) }
            .map_err(|_| StrError::Fault)?;
        // SAFETY: the copy just initialized all `n` bytes of `piece`.
        let piece = unsafe { core::slice::from_raw_parts(piece.as_ptr().cast::<u8>(), n) };
        if let Some(nul) = find_nul(piece) {
            return Ok(done + nul);
        }
        done += n;
    }
    Err(StrError::TooLong)
}

/// Copies in the NUL-terminated string at `src`, which with its NUL must
/// fit in `max` bytes, without the NUL. It goes in small pieces, so a
/// short string (a path, mostly) costs little whatever `max` is.
pub(crate) fn copy_in_str_vec(src: u64, max: usize) -> Result<Vec<u8>, StrError> {
    const PIECE: usize = 128;
    let page = vm::PAGE_SIZE;
    let mut piece = [0u8; PIECE];
    let mut out = Vec::new();
    let mut done = 0;
    while done < max {
        let at = src
            .checked_add(u64::try_from(done).map_err(|_| StrError::Fault)?)
            .ok_or(StrError::Fault)?;
        let to_page = usize::try_from(page - at % page).unwrap_or(usize::MAX);
        let n = to_page.min(PIECE).min(max - done);
        copy_in(&mut piece[..n], at).map_err(|_| StrError::Fault)?;
        if let Some(nul) = piece[..n].iter().position(|&b| b == 0) {
            out.extend_from_slice(&piece[..nul]);
            return Ok(out);
        }
        out.extend_from_slice(&piece[..n]);
        done += n;
    }
    Err(StrError::TooLong)
}

/// A typed user pointer.
pub(crate) struct UserPtr<T> {
    addr: u64,
    _type: PhantomData<fn() -> T>,
}

impl<T> Clone for UserPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for UserPtr<T> {}

impl<T> core::fmt::Debug for UserPtr<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "UserPtr({:#x})", self.addr)
    }
}

impl<T: Plain> UserPtr<T> {
    pub(crate) const fn new(addr: u64) -> Self {
        Self {
            addr,
            _type: PhantomData,
        }
    }

    /// Reads the value.
    pub(crate) fn read(self) -> Result<T, Fault> {
        let mut v = MaybeUninit::<T>::uninit();
        // SAFETY: the buffer is the value's own storage, writable for
        // `size_of::<T>()` bytes. They are not initialized, so no slice
        // of them is made: the copy routine gets the pointer.
        unsafe { copy_in_raw(v.as_mut_ptr().cast::<u8>(), size_of::<T>(), self.addr) }?;
        // SAFETY: every byte was written, and any bit pattern is a valid
        // `T` (`Plain`).
        Ok(unsafe { v.assume_init() })
    }

    /// Reads the value into `v`, in place: for a large one (a context)
    /// that would otherwise be copied again on its way out.
    pub(crate) fn read_into(self, v: &mut MaybeUninit<T>) -> Result<&T, Fault> {
        // SAFETY: the buffer is the value's own storage, writable for
        // `size_of::<T>()` bytes. They are not initialized, so no slice
        // of them is made: the copy routine gets the pointer.
        unsafe { copy_in_raw(v.as_mut_ptr().cast::<u8>(), size_of::<T>(), self.addr) }?;
        // SAFETY: every byte was written, and any bit pattern is a valid
        // `T` (`Plain`).
        Ok(unsafe { v.assume_init_ref() })
    }

    /// Writes `v`.
    pub(crate) fn write(self, v: &T) -> Result<(), Fault> {
        // SAFETY: `T` has no padding (`Plain`), so every byte is
        // initialized.
        let bytes = unsafe {
            core::slice::from_raw_parts(core::ptr::from_ref(v).cast::<u8>(), size_of::<T>())
        };
        copy_out(self.addr, bytes)
    }
}

/// Whether a word of `size` bytes at `addr` may be accessed as one: in the
/// user half, and on arm64 aligned (its exclusive accesses fault
/// otherwise, which FreeBSD reports as `EFAULT`; amd64 takes any).
fn word_ok(addr: u64, size: usize) -> bool {
    in_user(addr, size) && (cfg!(target_arch = "x86_64") || addr.is_multiple_of(size as u64))
}

/// Reads the 32-bit word at `addr` in one access (FreeBSD's `fueword32`).
pub(crate) fn load_u32(addr: u64) -> Result<u32, Fault> {
    if !word_ok(addr, 4) {
        return Err(Fault);
    }
    // SAFETY: the range was checked above.
    unsafe { arch::user::load_u32(addr) }.map_err(|_| Fault)
}

/// Reads the 64-bit word at `addr` in one access (`fueword`).
pub(crate) fn load_u64(addr: u64) -> Result<u64, Fault> {
    if !word_ok(addr, 8) {
        return Err(Fault);
    }
    // SAFETY: the range was checked above.
    unsafe { arch::user::load_u64(addr) }.map_err(|_| Fault)
}

/// Writes the 32-bit word at `addr` in one access (`suword32`).
pub(crate) fn store_u32(addr: u64, v: u32) -> Result<(), Fault> {
    if !word_ok(addr, 4) {
        return Err(Fault);
    }
    // SAFETY: the range was checked above.
    unsafe { arch::user::store_u32(addr, v) }.map_err(|_| Fault)
}

/// Compare-and-swap on the 32-bit word at `addr` (`casueword32`): returns
/// what it held, `old` exactly when it now holds `new`.
pub(crate) fn cas_u32(addr: u64, old: u32, new: u32) -> Result<u32, Fault> {
    if !word_ok(addr, 4) {
        return Err(Fault);
    }
    // SAFETY: the range was checked above.
    unsafe { arch::user::cas_u32(addr, old, new) }.map_err(|_| Fault)
}

/// [`cas_u32`] on a 64-bit word (`casueword`).
pub(crate) fn cas_u64(addr: u64, old: u64, new: u64) -> Result<u64, Fault> {
    if !word_ok(addr, 8) {
        return Err(Fault);
    }
    // SAFETY: the range was checked above.
    unsafe { arch::user::cas_u64(addr, old, new) }.map_err(|_| Fault)
}
