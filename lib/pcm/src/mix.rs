// SPDX-License-Identifier: BSD-2-Clause
//! Mixing streams by saturating addition. There is no separate clipping stage: saturation happens
//! in the sum, so a mix never wraps.

/// Adds `src` into `acc` sample by sample with saturation, over the shorter of the two.
/// Returns the number of samples mixed.
pub fn mix_into(acc: &mut [i32], src: &[i32]) -> usize {
    let mut n = 0;
    for (a, &s) in acc.iter_mut().zip(src) {
        *a = a.saturating_add(s);
        n += 1;
    }
    n
}

/// Sets every sample to silence.
pub fn silence(acc: &mut [i32]) {
    acc.fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Rng;

    #[test]
    fn saturates() {
        let mut a = [i32::MAX - 1, i32::MIN + 1, 5, 7];
        assert_eq!(mix_into(&mut a, &[10, -10, -5]), 3);
        assert_eq!(a, [i32::MAX, i32::MIN, 0, 7]);
    }

    #[test]
    fn commutative_and_silence_is_identity() {
        let mut rng = Rng(3);
        for _ in 0..200 {
            let x: [i32; 8] = core::array::from_fn(|_| rng.i32());
            let y: [i32; 8] = core::array::from_fn(|_| rng.i32());
            let (mut a, mut b) = (x, y);
            mix_into(&mut a, &y);
            mix_into(&mut b, &x);
            assert_eq!(a, b);
            let mut c = x;
            mix_into(&mut c, &[0; 8]);
            assert_eq!(c, x);
        }
        let mut s = [4; 3];
        silence(&mut s);
        assert_eq!(s, [0; 3]);
    }
}
