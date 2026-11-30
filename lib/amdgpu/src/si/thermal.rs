// SPDX-License-Identifier: MIT
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2021 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! Watching the GPU's heat and the Mac's power limit while power management
//! runs. The reference reacts to two thermal interrupts and, with the fork's
//! change, to the limit's events; nothing here handles the GPU's interrupts,
//! so [`Watch::look`] is called every so often, and when the limit changes.
//!
//! The reference's rule (`amdgpu_dpm_thermal_work_handler`): the interrupt
//! above the high trip point makes the GPU hot, and it stays so until it is
//! below the low one. The same handler runs when the Mac's limit changes, and
//! then takes the temperature alone: at or above the low point is hot, so a
//! limit lifted from a warm GPU leaves it held back until it cools.

use super::dpm::{self, Change, Design, Hardware, Running};
use super::survey;
use crate::atom;

/// The reference's trip points, in degrees Celsius
/// (`R600_TEMP_RANGE_MIN` and `_MAX`).
const COOL_BELOW_C: u16 = 90;
const HOT_AT_C: u16 = 120;

/// The GPU's temperature, or `None` if its register gives no answer.
#[must_use]
pub fn reading(register: u32) -> Option<u16> {
    (register != u32::MAX).then(|| survey::temperature_c(register))
}

/// Whether the GPU is too hot, from what was last decided and a reading. No
/// reading is taken for hot: holding back is what can be got wrong safely.
#[must_use]
pub fn too_hot(was: bool, temperature: Option<u16>) -> bool {
    match temperature {
        None => true,
        Some(t) if t >= HOT_AT_C => true,
        Some(t) if t < COOL_BELOW_C => false,
        Some(_) => was,
    }
}

/// [`too_hot`] when the Mac's limit has just changed: the temperature alone
/// decides, and warm is hot.
#[must_use]
pub fn too_hot_as_the_limit_changes(temperature: Option<u16>) -> bool {
    temperature.is_none_or(|t| t >= COOL_BELOW_C)
}

/// What has been said to power management so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Watch {
    platform_limit: bool,
    gpu_too_hot: bool,
}

/// What one look found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    pub temperature: Option<u16>,
    /// The GPU's own heat, if it changed: what is now said, and what that
    /// led to.
    pub gpu_heat: Option<(bool, Change)>,
    /// The same for the Mac's limit.
    pub platform_limit: Option<(bool, Change)>,
}

impl Watch {
    /// Reads the temperature and tells power management of anything that has
    /// changed, `platform_limit` being the Mac's limit now. Nothing is sent
    /// for what has not changed.
    ///
    /// The GPU's heat is said first, so that lifting the limit from a warm
    /// GPU does not for a moment allow all its levels.
    ///
    /// # Errors
    ///
    /// A switch that failed. What was not said is said at the next look.
    pub fn look<B: atom::Io>(
        &mut self,
        design: &Design<'_>,
        hw: &Hardware<'_, B>,
        running: &mut Running,
        platform_limit: bool,
    ) -> Result<Look, dpm::Error> {
        let temperature = reading(hw.registers.read32(survey::TEMPERATURE as usize * 4));
        let limit_changed = platform_limit != self.platform_limit;
        let hot = if limit_changed {
            too_hot_as_the_limit_changes(temperature)
        } else {
            too_hot(self.gpu_too_hot, temperature)
        };
        let mut look = Look {
            temperature,
            gpu_heat: None,
            platform_limit: None,
        };
        if hot != self.gpu_too_hot {
            let change = design.gpu_heat_changed(hw, running, hot)?;
            self.gpu_too_hot = hot;
            look.gpu_heat = Some((hot, change));
        }
        if limit_changed {
            let change = design.platform_limit_changed(hw, running, platform_limit)?;
            self.platform_limit = platform_limit;
            look.platform_limit = Some((platform_limit, change));
        }
        Ok(look)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_begins_at_the_high_point_and_ends_below_the_low_one() {
        // Cool stays cool up to the high point, hot stays hot down to the low.
        assert!(!too_hot(false, Some(119)));
        assert!(too_hot(false, Some(120)));
        assert!(too_hot(true, Some(90)));
        assert!(!too_hot(true, Some(89)));
        assert!(too_hot(false, None));
    }

    #[test]
    fn as_the_limit_changes_warm_is_hot() {
        assert!(!too_hot_as_the_limit_changes(Some(89)));
        assert!(too_hot_as_the_limit_changes(Some(90)));
        assert!(too_hot_as_the_limit_changes(None));
    }

    #[test]
    fn a_register_of_all_ones_is_no_reading() {
        assert_eq!(reading(u32::MAX), None);
        assert_eq!(reading(0x7a3d), Some(61));
    }
}
