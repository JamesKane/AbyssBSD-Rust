// SPDX-License-Identifier: BSD-2-Clause
//! Checks the WAV file QEMU wrote while `tests/user/hda.c` played (docs/AUDIO.md stage A2): the
//! signal that program plays arrives whole, in the right channels, with no gap and no change of
//! level.
//!
//! The program plays silence, 8 marker frames (left 20000, right -20000), then [`TONE_FRAMES`]
//! frames of a 1 kHz sine on the left (amplitude 16000) and a 2 kHz sine on the right
//! (amplitude 8000), then silence. QEMU's file writer leaves the header's sizes at zero when it is
//! stopped, so the data is whatever follows the 44-byte header.

/// One period of 1 kHz at 48 kHz, amplitude 8000 (`TONE_1KHZ_48K` of the HD Audio crate).
const TONE: [i16; 48] = [
    0, 1044, 2071, 3061, 4000, 4870, 5657, 6347, 6928, 7391, 7727, 7932, 8000, 7932, 7727, 7391,
    6928, 6347, 5657, 4870, 4000, 3061, 2071, 1044, 0, -1044, -2071, -3061, -4000, -4870, -5657,
    -6347, -6928, -7391, -7727, -7932, -8000, -7932, -7727, -7391, -6928, -6347, -5657, -4870,
    -4000, -3061, -2071, -1044,
];

/// Frames of tone the program plays.
const TONE_FRAMES: usize = 38_400;
/// The marker's frames and values.
const MARKER_FRAMES: usize = 8;
const MARKER: (i16, i16) = (20_000, -20_000);
/// How far a sample may be from what was played: QEMU's mixing scales by a volume that is 1.0 at
/// full level.
const TOLERANCE: i32 = 1;

/// The frame `n` of the tone, as the program makes it.
fn expected(n: usize) -> (i16, i16) {
    (2 * TONE[n % 48], TONE[(2 * n) % 48])
}

/// Checks `file`, a WAV of 16-bit stereo; returns a summary line.
///
/// # Errors
///
/// What is wrong with the signal: no marker, a short tone, or a sample that is not what was
/// played.
pub(crate) fn check(file: &[u8]) -> Result<String, String> {
    if file.len() < 44 || &file[..4] != b"RIFF" || &file[8..12] != b"WAVE" {
        return Err(format!("not a WAV file ({} bytes)", file.len()));
    }
    // The format chunk: 1 channel count, rate, bits.
    let channels = u16::from_le_bytes([file[22], file[23]]);
    let rate = u32::from_le_bytes([file[24], file[25], file[26], file[27]]);
    let bits = u16::from_le_bytes([file[34], file[35]]);
    if (channels, rate, bits) != (2, 48_000, 16) {
        return Err(format!(
            "the file is {channels} channels, {rate} Hz, {bits} bits"
        ));
    }
    let frames: Vec<(i16, i16)> = file[44..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|f| {
            (
                i16::from_le_bytes([f[0], f[1]]),
                i16::from_le_bytes([f[2], f[3]]),
            )
        })
        .collect();
    let first_sound = frames
        .iter()
        .position(|&f| f != (0, 0))
        .ok_or("the file is silent")?;
    let marker = &frames[first_sound..frames.len().min(first_sound + MARKER_FRAMES)];
    if marker.len() < MARKER_FRAMES || marker.iter().any(|&f| f != MARKER) {
        return Err(format!(
            "the first sound is not the marker: frame {first_sound} is {:?}",
            frames[first_sound]
        ));
    }
    let tone = &frames[first_sound + MARKER_FRAMES..];
    if tone.len() < TONE_FRAMES {
        return Err(format!(
            "the tone is short: {} of {TONE_FRAMES} frames reached the file",
            tone.len()
        ));
    }
    let mut worst = 0i32;
    for (n, &(l, r)) in tone[..TONE_FRAMES].iter().enumerate() {
        let (el, er) = expected(n);
        let d = (i32::from(l) - i32::from(el))
            .abs()
            .max((i32::from(r) - i32::from(er)).abs());
        worst = worst.max(d);
        if d > TOLERANCE {
            return Err(format!(
                "frame {n} of the tone is ({l}, {r}), not ({el}, {er})"
            ));
        }
    }
    Ok(format!(
        "the marker at frame {first_sound}, then {TONE_FRAMES} frames of tone, the worst sample {worst} off"
    ))
}

/// The level the native client plays after the tone, and what it plays after that (`native.c`).
const LEVEL_VALUE: i16 = 30_000;
const LEVEL_FRAMES: usize = 9_600;

/// What the native client's file holds beyond the tone ([`check`] has passed): a level that a second
/// client halves while it plays (so the file has the full level, then one lower, steady value),
/// then a ramp that falls by one a frame, in runs (the stream left this device for another and
/// came back, so each run is whole and the runs have gaps).
///
/// # Errors
///
/// What is missing or out of order.
pub(crate) fn check_native(file: &[u8]) -> Result<String, String> {
    let frames: Vec<(i16, i16)> = file[44..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|f| {
            (
                i16::from_le_bytes([f[0], f[1]]),
                i16::from_le_bytes([f[2], f[3]]),
            )
        })
        .collect();
    let first = frames
        .iter()
        .position(|&f| f != (0, 0))
        .ok_or("the file is silent")?;
    let level_at = first + MARKER_FRAMES + TONE_FRAMES;
    let level = frames
        .get(level_at..level_at + LEVEL_FRAMES)
        .ok_or("the file ends before the level")?;
    let full = level
        .iter()
        .filter(|&&f| f == (LEVEL_VALUE, LEVEL_VALUE))
        .count();
    let mut reduced: Vec<i16> = level
        .iter()
        .filter(|&&f| f != (LEVEL_VALUE, LEVEL_VALUE))
        .map(|&(l, r)| if l == r { l } else { i16::MAX })
        .collect();
    reduced.sort_unstable();
    reduced.dedup();
    if full == 0 {
        return Err("the level never plays at full gain".into());
    }
    if reduced.len() != 1 || reduced[0] <= 0 || reduced[0] >= LEVEL_VALUE {
        return Err(format!(
            "after the gain change the level is not one lower value: {reduced:?}"
        ));
    }
    let ramp = &frames[level_at + LEVEL_FRAMES..];
    let (mut runs, mut run_frames, mut breaks, mut skips) = (0usize, 0usize, 0usize, 0usize);
    let mut prev: Option<i16> = None;
    for &(l, r) in ramp {
        if l == r && l <= -100 {
            match prev {
                Some(p) if p.checked_sub(1) == Some(l) || (p == -20_099 && l == -100) => {}
                // Frames that played on the other device are missing here: a step of more than
                // one, never a repeat or a step back.
                Some(p) if l < p => skips += 1,
                Some(_) => breaks += 1,
                None => runs += 1,
            }
            run_frames += 1;
            prev = Some(l);
        } else {
            prev = None;
        }
    }
    // The stream played on the other device between the move away and back: one skip (the frames
    // it played there), and no frame played twice or out of order.
    if breaks != 0 || skips > 1 || run_frames < 2000 {
        return Err(format!(
            "the ramp has {run_frames} frames in {runs} runs, {skips} skips, {breaks} repeats or steps back"
        ));
    }
    Ok(format!(
        "the level at full gain ({full} frames) then {} after the gain change, and a ramp of {run_frames} frames falling by one a frame with {skips} skip (the frames played on the other device)",
        reduced[0]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(frames: &[(i16, i16)]) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\0\0\0\0".to_vec();
        for &(l, r) in frames {
            v.extend_from_slice(&l.to_le_bytes());
            v.extend_from_slice(&r.to_le_bytes());
        }
        v
    }

    fn played() -> Vec<(i16, i16)> {
        let mut f = vec![(0, 0); 9600];
        f.extend(std::iter::repeat_n(MARKER, MARKER_FRAMES));
        f.extend((0..TONE_FRAMES).map(expected));
        f.extend(vec![(0, 0); 100]);
        f
    }

    #[test]
    fn the_signal_that_was_played_passes() {
        let r = check(&wav(&played())).unwrap();
        assert!(r.contains("frame 9600"), "{r}");
    }

    #[test]
    fn a_gap_a_short_tone_and_a_swap_fail() {
        let mut f = played();
        f[9600 + MARKER_FRAMES + 1000] = (0, 0);
        assert!(check(&wav(&f)).unwrap_err().contains("frame 1000"));
        let f = &played()[..9600 + MARKER_FRAMES + 5000];
        assert!(check(&wav(f)).unwrap_err().contains("short"));
        let swapped: Vec<_> = played().into_iter().map(|(l, r)| (r, l)).collect();
        assert!(check(&wav(&swapped)).is_err());
        assert!(check(&wav(&[(0, 0); 10])).unwrap_err().contains("silent"));
    }
}
