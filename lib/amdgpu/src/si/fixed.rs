// SPDX-License-Identifier: MIT
// Copyright 2009 Red Hat Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The 32.32 fixed-point arithmetic of `drm_fixed.h` (authors: Dave Airlie
//! and Christian König), which the controller's leakage table is computed
//! with. It must round and shift exactly as the reference does, or the table
//! differs: the trace of the machine holds the reference's answers.

/// A signed 32.32 fixed-point number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fixed(pub i64);

const POINT: u32 = 32;
/// The number one.
pub const ONE: Fixed = Fixed(1 << POINT);

/// The highest bit that differs from the sign, or 0.
fn top_bit(a: i64) -> u32 {
    let sign = (a < 0) as i64;
    (1..=62u32)
        .rev()
        .find(|shift| (a >> shift) & 1 != sign)
        .unwrap_or(0)
}

impl Fixed {
    /// A whole number.
    #[must_use]
    pub fn whole(a: i32) -> Self {
        Self(i64::from(a) << POINT)
    }

    /// `value` divided by `denominator` as a fixed-point number: `value` made
    /// fixed, then divided as an integer (truncating).
    #[must_use]
    pub fn ratio(value: i32, denominator: i64) -> Self {
        Self(Self::whole(value).0 / denominator)
    }

    /// The whole part, rounding down.
    #[must_use]
    pub fn floor(self) -> i64 {
        self.0 >> POINT
    }

    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self(self.0.wrapping_add(other.0))
    }

    /// Multiplication, dropping as many low bits of the operands as the
    /// product needs.
    #[must_use]
    pub fn times(self, other: Self) -> Self {
        let (mut a, mut b) = (self.0, other.0);
        let mut shift = top_bit(a) + top_bit(b);
        if shift > 61 {
            shift -= 61;
            a >>= (shift >> 1) + (shift & 1);
            b >>= shift >> 1;
        } else {
            shift = 0;
        }
        let product = a.wrapping_mul(b);
        Self(if shift > POINT {
            product << (shift - POINT)
        } else {
            product >> (POINT - shift)
        })
    }

    /// Division; zero for a divisor that comes out zero (the reference would
    /// fault).
    #[must_use]
    pub fn over(self, other: Self) -> Self {
        let shift = 62 - top_bit(self.0);
        let a = self.0 << shift;
        let mut b = other.0;
        if shift < POINT {
            b >>= POINT - shift;
        }
        let quotient = a.checked_div(b).unwrap_or(0);
        Self(if shift > POINT {
            quotient >> (shift - POINT)
        } else {
            quotient
        })
    }

    /// e to the power of this, by its series, to a millionth.
    #[must_use]
    pub fn exp(self) -> Self {
        let tolerance = ONE.0 / 1_000_000;
        let magnitude = self.0.wrapping_abs();
        let mut sum = ONE.0;
        let mut term = magnitude;
        let mut count = 1i64;
        while term >= tolerance {
            sum = sum.wrapping_add(term);
            count += 1;
            term = Self(term).times(Self(magnitude / count)).0;
        }
        if self.0 < 0 {
            ONE.over(Self(sum))
        } else {
            Self(sum)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Fixed, b: f64) -> bool {
        // Only to check the shape; the exact bits are the trace's to judge.
        #[allow(clippy::cast_precision_loss)]
        let got = a.0 as f64 / 4_294_967_296.0;
        (got - b).abs() < b.abs() * 1e-4 + 1e-5
    }

    #[test]
    fn arithmetic_on_simple_values() {
        let two = Fixed::whole(2);
        let half = Fixed::ratio(1, 2);
        assert_eq!(two.times(half), ONE);
        assert_eq!(ONE.over(two), half);
        assert_eq!(Fixed::whole(-3).floor(), -3);
        assert!(close(Fixed::whole(1).exp(), core::f64::consts::E));
        assert!(close(Fixed::whole(-1).exp(), 1.0 / core::f64::consts::E));
        assert!(close(
            Fixed::whole(40_000).times(Fixed::whole(40_000)),
            1.6e9
        ));
        assert_eq!(Fixed::whole(1).over(Fixed(0)), Fixed(0));
    }
}
