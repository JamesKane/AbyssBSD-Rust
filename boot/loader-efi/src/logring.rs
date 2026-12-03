// SPDX-License-Identifier: BSD-2-Clause
//! The persistent log ring (format: `lib/base/logring`).
//!
//! Its address is kept in an NV variable so the next boot finds it. If the
//! memory there still holds a valid ring, its contents (the previous boot's
//! kernel log) are saved to `EFI/ABYSS/PREVLOG.TXT` before the ring is
//! reformatted for this boot. For a new ring the loader picks the lowest
//! free memory above 16 MiB: firmware allocates top-down, so low memory is
//! the least likely to be reused before the loader runs again.
//!
//! Each boot also writes what it found to `EFI/ABYSS/LOGRING.TXT`: on a
//! machine without a serial port, that is where to learn why no previous
//! log was saved. It is a file of its own, so a boot that finds nothing
//! does not replace a log an earlier boot saved.

use addr::{PhysAddr, PhysRange};
use efi::{File, Guid, Mode, Status, SystemTable};
use logring::Ring;

use crate::tracked;

/// The AbyssBSD vendor GUID for loader variables.
const VENDOR: Guid = Guid::must_parse("6A3C2F1E-8B4D-4E7A-9C15-41B5A59D0B17");
const VARIABLE: [u16; 13] = efi::ucs2("AbyssLogRing");
const SIZE: usize = 256 * 1024;
const PAGES: usize = SIZE / 4096;
const SAVE_PATH: &str = "EFI/ABYSS/PREVLOG.TXT";
const REPORT_PATH: &str = "EFI/ABYSS/LOGRING.TXT";
/// How much of memory that holds no ring the report shows.
const SHOWN: usize = 40;

/// What became of the previous boot's log.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// The previous boot's log was saved.
    Recovered(u64),
    /// No variable names a previous ring.
    NoVariable,
    /// The firmware would not give back the previous ring's memory.
    Refused(u64, Status),
    /// The previous ring's memory holds no ring now: its first bytes.
    NotARing(u64, [u8; SHOWN]),
    /// The previous ring held nothing.
    Empty,
    /// The previous log could not be written to the ESP.
    NotSaved,
}

impl core::fmt::Display for Outcome {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Recovered(n) => write!(
                f,
                "saved {n} bytes of the previous boot's log to {SAVE_PATH}"
            ),
            Self::NoVariable => f.write_str("no previous log: no variable names a ring"),
            Self::Refused(at, why) => {
                write!(f, "no previous log: the firmware kept {at:#x} ({why:?})")
            }
            Self::NotARing(at, bytes) => {
                write!(f, "no previous log: no ring at {at:#x}, which begins")?;
                bytes.iter().try_for_each(|b| write!(f, " {b:02x}"))
            }
            Self::Empty => f.write_str("no previous log: the ring was empty"),
            Self::NotSaved => f.write_str("the previous log could not be saved"),
        }
    }
}

/// Sets up the ring for this boot, saving the previous log through `root`.
pub(crate) fn setup(st: &SystemTable, root: &File<'_>) -> Option<(bootproto::LogRing, Outcome)> {
    let mut var = [0u8; 8];
    let previous = st
        .get_variable(&VARIABLE, VENDOR, &mut var)
        .ok()
        .filter(|&n| n == 8)
        .map(|_| u64::from_le_bytes(var))
        .filter(|a| a % 4096 == 0 && *a != 0);

    let outcome = match previous.map(|a| (a, tracked::log_ring(st, Some(a), PAGES))) {
        None => Outcome::NoVariable,
        Some((at, Err(why))) => Outcome::Refused(at, why),
        Some((addr, Ok(_))) => {
            // The same memory serves again, ring or not.
            // SAFETY: `tracked::log_ring` just allocated `PAGES` pages at
            // `addr` for the ring, and no reference to them exists yet.
            let (outcome, boots) = unsafe { recover(root, addr) };
            // SAFETY: the same pages; `recover` has returned, so its slices
            // and the `Ring` over them are gone, and this slice is the only
            // reference to the memory.
            let memory = unsafe { region(addr) };
            Ring::format(memory, boots).ok()?;
            let recovered = match outcome {
                Outcome::Recovered(n) => n,
                _ => 0,
            };
            report(root, addr, boots, &outcome);
            return Some((describe(addr, recovered, boots), outcome));
        }
    };
    let addr = quiet_spot(st)
        .and_then(|a| tracked::log_ring(st, Some(a), PAGES).ok())
        .or_else(|| tracked::log_ring(st, None, PAGES).ok())?;
    // SAFETY: `tracked::log_ring` just allocated `PAGES` pages at `addr`
    // for the ring, and nothing else has made a reference to them.
    let memory = unsafe { region(addr) };
    Ring::format(memory, 1).ok()?;
    // Without the variable the next boot cannot find the ring; still use
    // it for this boot.
    let _ = st.set_variable(&VARIABLE, VENDOR, &addr.to_le_bytes());
    report(root, addr, 1, &outcome);
    Some((describe(addr, 0, 1), outcome))
}

/// Saves the log of the ring at `addr`, and gives this boot's number.
///
/// # Safety
///
/// `addr` must be the start of `PAGES` pages allocated as log-ring memory
/// (`tracked::log_ring`), and no reference to that memory may be live.
unsafe fn recover(root: &File<'_>, addr: u64) -> (Outcome, u64) {
    // SAFETY: the caller's contract is `region`'s; this is the only
    // reference to the memory until the next statement ends.
    let memory = unsafe { region(addr) };
    let mut first = [0u8; SHOWN];
    first.copy_from_slice(&memory[..SHOWN]);
    let Ok(ring) = Ring::open(memory) else {
        return (Outcome::NotARing(addr, first), 1);
    };
    let (a, b) = ring.contents();
    let len = (a.len() + b.len()) as u64;
    let outcome = if len == 0 {
        Outcome::Empty
    } else if save(root, a, b) {
        Outcome::Recovered(len)
    } else {
        Outcome::NotSaved
    };
    (outcome, ring.boots() + 1)
}

/// Writes this boot's line to the ESP, replacing the last one. Nothing
/// depends on it, so a failure is ignored.
fn report(root: &File<'_>, addr: u64, boots: u64, outcome: &Outcome) {
    let line = alloc::format!("loader: log ring at {addr:#x}, boot {boots}: {outcome}\n");
    let _ = write_file(root, REPORT_PATH, &[line.as_bytes()]);
}

fn describe(addr: u64, recovered: u64, boots: u64) -> bootproto::LogRing {
    bootproto::LogRing {
        region: PhysRange::from_len(PhysAddr::new(addr), SIZE as u64).unwrap_or(PhysRange {
            start: PhysAddr::new(addr),
            end: PhysAddr::new(addr),
        }),
        recovered,
        boots,
    }
}

/// The memory of the ring at `addr`.
///
/// # Safety
///
/// `addr` must be the start of `PAGES` pages allocated as log-ring memory
/// (`tracked::log_ring`), and the slice returned must be the only reference
/// to that memory for as long as it (or a `Ring` made over it) is used: the
/// caller must be done with one slice before it asks for the next.
unsafe fn region(addr: u64) -> &'static mut [u8] {
    // SAFETY: by the contract above the pages are allocated, `SIZE` bytes
    // long and referred to by nothing else; the loader runs identity mapped.
    unsafe { core::slice::from_raw_parts_mut(addr as *mut u8, SIZE) }
}

/// Writes the two halves of the log to the ESP, replacing an older copy.
fn save(root: &File<'_>, a: &[u8], b: &[u8]) -> bool {
    write_file(root, SAVE_PATH, &[a, b])
}

/// The most one write is given. The X870E's firmware returns
/// `EFI_UNSUPPORTED` for a single write of a log of some 180 KiB from the
/// ring, after allocating the whole file and writing part of it, and then
/// loses those clusters; in writes of 32 KiB the same logs, and larger,
/// are saved.
const WRITE_STEP: usize = 32 * 1024;

/// Replaces the file at `path` with `parts`, one after another, or leaves
/// none.
fn write_file(root: &File<'_>, path: &str, parts: &[&[u8]]) -> bool {
    if let Ok(old) = root.open(path, Mode::Create) {
        let _ = old.delete();
    }
    let Ok(f) = root.open(path, Mode::Create) else {
        return false;
    };
    f.write_whole_or_delete(parts, WRITE_STEP).is_ok()
}

/// The middle of the largest free region, 2 MiB aligned.
fn quiet_spot(st: &SystemTable) -> Option<u64> {
    let size = st.memory_map_size().ok()?;
    let mut buf = alloc::vec![0u8; size];
    let map = st.memory_map(&mut buf).ok()?;
    let largest = map
        .iter()
        .filter(|d| d.kind == efi::MemoryType::CONVENTIONAL)
        .max_by_key(|d| d.pages)?;
    let end = largest.start + largest.pages * 4096;
    let mid = addr::align_down(largest.start + largest.pages * 2048, 2 << 20);
    (mid >= largest.start && mid + SIZE as u64 <= end).then_some(mid)
}
