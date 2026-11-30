// SPDX-License-Identifier: BSD-2-Clause
//! AMD behind `drmn`, by generation: [`rdna2`] (the Ryzen 7000 integrated
//! Radeon) and [`si`] (Southern Islands: the Mac Pro's FirePro D700s). They
//! share nothing here; what they share is in `amdgpu`.

pub(crate) mod rdna2;
pub(crate) mod si;
