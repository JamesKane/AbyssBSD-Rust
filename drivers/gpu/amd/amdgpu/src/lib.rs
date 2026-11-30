// SPDX-License-Identifier: MIT
// Copyright 2018 Advanced Micro Devices, Inc.
// Copyright 2018-2024 Advanced Micro Devices, Inc. All rights reserved.
// Copyright (C) 2018  Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! AMD GPUs, without hardware: what a driver reads from them and what it
//! writes to them, as functions over a register window it is given.
//!
//! Each generation has a module of its own: [`rdna2`] (the Ryzen 7000
//! integrated Radeon) and [`si`] (Southern Islands: the Mac Pro's FirePro
//! D700s). Here at the top is what both use: the Video BIOS ([`vbios`]) and
//! its command tables ([`atom`]), the register window ([`regs`]) and the
//! firmware files' common header ([`gcfw`]).
//!
//! The layouts come from sources that are MIT-licensed files of AMD's
//! driver, and from clean-room specifications of them, so these files are
//! MIT too with AMD's notice kept.
//!
//! Everything read from a device is untrusted: every offset and count is
//! checked, and malformed data is an error, never a panic.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod atom;
pub mod gcfw;
pub mod rdna2;
pub mod regs;
pub mod si;
pub mod vbios;
