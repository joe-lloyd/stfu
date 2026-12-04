//! What the pill's bars are made from: how loud the voice is in eight frequency bands, 15 times
//! a second. This only measures; the pill decides how to draw it (src/voice.ts), so its styles
//! can be switched without touching the audio thread. Plain arithmetic on samples, so it runs
//! inside the microphone callback and its tests need no device.

/// Frequency bands, lowest first.
pub const BANDS: usize = 8;
/// Sets of levels per second. Each set is one message that wakes the pill's page and redraws it.
const PER_SECOND: u32 = 15;
/// Band centres in Hz, log-spaced from the pitch of a deep voice to the hiss of an "s".
const CENTRES: [f32; BANDS] = [150.0, 254.0, 430.0, 729.0, 1235.0, 2091.0, 3542.0, 6000.0];
/// Bandwidth of each filter: about two thirds of an octave, so neighbouring bands just meet.
const Q: f32 = 1.9;
/// Everything below this is cut before the bands: a microphone's DC offset, mains hum and desk
/// rumble are no voice, and left in they would swamp the lowest band.
const LOW_CUT: f32 = 100.0;
/// The quietest level sent, in dB below full scale. A level is one byte in half-dB steps up from
/// here, so 0 means nothing at all and 240 is a full-scale sine.
const FLOOR_DB: f32 = -120.0;

/// A second-order filter from the RBJ audio EQ cookbook.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    /// Passes `centre` Hz at 0 dB and less the further a sound is from it.
    fn band_pass(centre: f32, rate: u32) -> Self {
        // Kept below the Nyquist frequency, for microphones that run at a low sample rate.
        let w0 = std::f32::consts::TAU * centre.min(rate as f32 * 0.45) / rate as f32;
        let alpha = w0.sin() / (2.0 * Q);
        Self::new([alpha, 0.0, -alpha], [1.0 + alpha, -2.0 * w0.cos(), 1.0 - alpha])
    }

    /// Passes everything above `cutoff` Hz, with no bump at the corner.
    fn high_pass(cutoff: f32, rate: u32) -> Self {
        let w0 = std::f32::consts::TAU * cutoff / rate as f32;
        let alpha = w0.sin() / std::f32::consts::SQRT_2;
        let c = w0.cos();
        Self::new([(1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0], [1.0 + alpha, -2.0 * c, 1.0 - alpha])
    }

    fn new(b: [f32; 3], a: [f32; 3]) -> Self {
        let [b0, b1, b2] = b.map(|x| x / a[0]);
        Self { b0, b1, b2, a1: a[1] / a[0], a2: a[2] / a[0], x1: 0.0, x2: 0.0, y1: 0.0, y2: 0.0 }
    }

    fn next(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        // In digital silence the output decays into subnormal floats, which are slow on x86.
        let y = if y.abs() < 1e-20 { 0.0 } else { y };
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Turns interleaved microphone samples into band levels, by sample count rather than wall
/// clock, so the pill gets an even 15 sets a second however the device sizes its buffers.
pub struct Bands {
    channels: usize,
    /// Frames, one sample per channel, per set of levels.
    window: usize,
    left: usize,
    /// The current frame's samples summed so far, and how many there are.
    mix: f32,
    mixed: usize,
    low_cut: Biquad,
    filters: [Biquad; BANDS],
    /// Each band's sum of squares over the current window.
    energy: [f32; BANDS],
}

impl Bands {
    pub fn new(rate: u32, channels: u16) -> Self {
        let window = (rate / PER_SECOND).max(1) as usize;
        Self {
            channels: channels.max(1) as usize,
            window,
            left: window,
            mix: 0.0,
            mixed: 0,
            low_cut: Biquad::high_pass(LOW_CUT, rate),
            filters: CENTRES.map(|centre| Biquad::band_pass(centre, rate)),
            energy: [0.0; BANDS],
        }
    }

    /// Takes the next samples and calls `emit` with each set of levels that is now complete,
    /// oldest first: one byte per band, lowest band first, in half-dB steps up from `FLOOR_DB`.
    pub fn feed(&mut self, data: &[f32], mut emit: impl FnMut([u8; BANDS])) {
        for &sample in data {
            self.mix += if sample.is_finite() { sample } else { 0.0 };
            self.mixed += 1;
            if self.mixed < self.channels {
                continue;
            }
            let x = self.low_cut.next(self.mix / self.channels as f32);
            self.mix = 0.0;
            self.mixed = 0;
            for (filter, energy) in self.filters.iter_mut().zip(&mut self.energy) {
                let y = filter.next(x);
                *energy += y * y;
            }
            self.left -= 1;
            if self.left == 0 {
                self.left = self.window;
                emit(self.levels());
            }
        }
    }

    /// Closes a window: each band's loudness in dB, as a byte.
    fn levels(&mut self) -> [u8; BANDS] {
        let window = self.window as f32;
        std::mem::take(&mut self.energy).map(|energy| {
            let db = 10.0 * (energy / window).log10();
            // Silence is minus infinity, which clamps to 0.
            ((db - FLOOR_DB) * 2.0).round().clamp(0.0, 255.0) as u8
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// `seconds` of a sine at `freq` Hz, mono.
    fn tone(freq: f32, amp: f32, seconds: f32) -> Vec<f32> {
        let n = (RATE as f32 * seconds) as usize;
        (0..n).map(|i| amp * (std::f32::consts::TAU * freq * i as f32 / RATE as f32).sin()).collect()
    }

    fn levels(audio: &[f32]) -> Vec<[u8; BANDS]> {
        let mut bands = Bands::new(RATE, 1);
        let mut out = Vec::new();
        for c in audio.chunks(512) {
            bands.feed(c, |l| out.push(l));
        }
        out
    }

    /// The levels once `audio` has played for a second.
    fn settled(audio: &[f32]) -> [u8; BANDS] {
        *levels(audio).last().unwrap()
    }

    #[test]
    fn levels_come_fifteen_a_second_however_buffers_are_sized() {
        let mut bands = Bands::new(48_000, 2);
        let stereo: Vec<f32> = tone(440.0, 0.05, 1.0).iter().flat_map(|&s| [s, s]).collect();
        let mut count = 0;
        for c in stereo.chunks(941) {
            bands.feed(c, |_| count += 1);
        }
        assert_eq!(count, 15);
    }

    #[test]
    fn a_tone_is_loudest_in_its_own_band() {
        for (freq, band) in [(150.0, 0), (729.0, 3), (6000.0, 7)] {
            let l = settled(&tone(freq, 0.1, 1.0));
            let loudest = (0..BANDS).max_by_key(|&k| l[k]).unwrap();
            assert_eq!(loudest, band, "{freq} Hz: {l:?}");
        }
    }

    #[test]
    fn levels_are_half_decibels_below_full_scale() {
        // A sine of amplitude 0.5 is 9 dB below full scale: 111 dB above the floor, 222 half-dBs.
        let loud = settled(&tone(729.0, 0.5, 1.0))[3];
        let quiet = settled(&tone(729.0, 0.05, 1.0))[3];
        assert!(loud.abs_diff(222) <= 1, "{loud}");
        assert!((loud - quiet).abs_diff(40) <= 1, "20 dB apart: {loud} and {quiet}");
    }

    #[test]
    fn hum_and_a_dc_offset_stay_out_of_the_bands() {
        let voice = settled(&tone(150.0, 0.5, 1.0))[0];
        let hum = settled(&tone(50.0, 0.5, 1.0))[0];
        assert!(voice - hum >= 50, "mains hum 25 dB under a voice as loud: {voice} and {hum}");
        let offset = settled(&vec![0.2; RATE as usize]);
        assert!(offset.iter().all(|&l| l <= 20), "{offset:?}");
    }

    #[test]
    fn silence_is_zero_and_bad_samples_do_no_harm() {
        assert_eq!(settled(&vec![0.0; RATE as usize / 2]), [0; BANDS]);
        let clean = settled(&tone(729.0, 0.1, 1.0));
        let mut bad = tone(729.0, 0.1, 1.0);
        bad[100] = f32::NAN;
        bad[200] = f32::INFINITY;
        let after = settled(&bad);
        assert!(after.iter().zip(clean).all(|(a, c)| a.abs_diff(c) <= 1), "{after:?} against {clean:?}");
    }
}
