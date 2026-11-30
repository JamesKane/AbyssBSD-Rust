// SPDX-License-Identifier: BSD-2-Clause
//! The common header of AMD's firmware files, which every generation's files
//! start with: each generation reads what follows its own way. Every offset
//! and size in a file is untrusted input and is checked in 64 bits.

/// Why a file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than its header.
    Short,
    /// The size field is not the file's length (RLC files excepted).
    Size,
    /// The header size, payload offset or payload size do not fit.
    Layout,
    /// A header version this does not read.
    Version,
    /// An offset and size pair outside the file.
    Range,
}

pub(crate) fn le32(b: &[u8], at: usize) -> Option<u32> {
    let w = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    let w = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([w[0], w[1]]))
}

/// The common header of a file (02 section 2): its major and minor version
/// and the main image.
pub(crate) struct Header<'a> {
    pub(crate) major: u16,
    pub(crate) minor: u16,
    pub(crate) payload: &'a [u8],
}

pub(crate) fn header(file: &[u8], size_must_match: bool) -> Result<Header<'_>, Error> {
    if file.len() < 0x20 {
        return Err(Error::Short);
    }
    let size = le32(file, 0).ok_or(Error::Short)?;
    let header_size = u64::from(le32(file, 4).ok_or(Error::Short)?);
    let payload_size = u64::from(le32(file, 0x14).ok_or(Error::Short)?);
    let payload_at = u64::from(le32(file, 0x18).ok_or(Error::Short)?);
    if size_must_match && u64::from(size) != file.len() as u64 {
        return Err(Error::Size);
    }
    if header_size > payload_at || header_size < 0x20 {
        return Err(Error::Layout);
    }
    let end = payload_at.checked_add(payload_size).ok_or(Error::Layout)?;
    if end > file.len() as u64 {
        return Err(Error::Layout);
    }
    Ok(Header {
        major: le16(file, 8).ok_or(Error::Short)?,
        minor: le16(file, 0xa).ok_or(Error::Short)?,
        payload: &file[usize::try_from(payload_at).map_err(|_| Error::Layout)?
            ..usize::try_from(end).map_err(|_| Error::Layout)?],
    })
}
