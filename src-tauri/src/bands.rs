//! The pill's equalizer: how loud the voice is in eight frequency bands, 15 times a second.
//! Plain arithmetic on samples, so it runs inside the microphone callback and its tests need no
//! device.

/// Frequency bands. The pill draws the lowest in its centre and mirrors the rest outwards.
pub const BANDS: usize = 8;
/// Band heights per second. Each set is one message that wakes the pill's page and redraws it.
const PER_SECOND: u32 = 15;
/// Band centres in Hz, log-spaced from the pitch of a deep voice to the hiss of an "s".
const CENTRES: [f32; BANDS] = [150.0, 254.0, 430.0, 729.0, 1235.0, 2091.0, 3542.0, 6000.0];
/// Bandwidth of each filter: about two thirds of an octave, so neighbouring bands just meet.
const Q: f32 = 1.9;
/// Boost per band in dB. A voice carries less energy the higher the band; with these, the
/// loudest tenth of normal speech at a normal microphone level fills about 85% of each bar.
const GAIN_DB: [f32; BANDS] = [24.7, 25.7, 27.2, 28.4, 32.0, 35.4, 38.2, 38.9];
/// How far a bar moves towards a louder band in one step.
const ATTACK: f32 = 0.5;
/// How much of its height a bar keeps in one step when its band gets quieter. Together with
/// `ATTACK`, bars rise quickly and settle slowly, so they follow syllables without flickering.
const RELEASE: f32 = 0.8;

/// A band-pass filter: the RBJ cookbook biquad with a 0 dB peak, where b1 is 0 and b2 is -b0.
#[derive(Clone, Copy)]
struct BandPass {
    b0: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl BandPass {
    fn new(centre: f32, rate: u32) -> Self {
        // Kept below the Nyquist frequency, for microphones that run at a low sample rate.
        let w0 = std::f32::consts::TAU * centre.min(rate as f32 * 0.45) / rate as f32;
        let alpha = w0.sin() / (2.0 * Q);
        let a0 = 1.0 + alpha;
        Self { b0: alpha / a0, a1: -2.0 * w0.cos() / a0, a2: (1.0 - alpha) / a0, x1: 0.0, x2: 0.0, y1: 0.0, y2: 0.0 }
    }

    fn next(&mut self, x: f32) -> f32 {
        let y = self.b0 * (x - self.x2) - self.a1 * self.y1 - self.a2 * self.y2;
        // In digital silence the output decays into subnormal floats, which are slow on x86.
        let y = if y.abs() < 1e-20 { 0.0 } else { y };
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Turns interleaved microphone samples into band heights, by sample count rather than wall
/// clock, so the pill gets an even 15 a second however the device sizes its buffers.
pub struct Bands {
    channels: usize,
    /// Frames, one sample per channel, per set of heights.
    window: usize,
    left: usize,
    /// The current frame's samples summed so far, and how many there are.
    mix: f32,
    mixed: usize,
    filters: [BandPass; BANDS],
    energy: [f32; BANDS],
    gain: [f32; BANDS],
    shown: [f32; BANDS],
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
            filters: CENTRES.map(|centre| BandPass::new(centre, rate)),
            energy: [0.0; BANDS],
            gain: GAIN_DB.map(|db| 10f32.powf(db / 20.0)),
            shown: [0.0; BANDS],
        }
    }

    /// Takes the next samples and calls `emit` with each set of heights that is now complete,
    /// oldest first: one byte per band, lowest band first, from 0 for silence to 255 for a full
    /// bar.
    pub fn feed(&mut self, data: &[f32], mut emit: impl FnMut([u8; BANDS])) {
        for &sample in data {
            self.mix += if sample.is_finite() { sample } else { 0.0 };
            self.mixed += 1;
            if self.mixed < self.channels {
                continue;
            }
            let x = self.mix / self.channels as f32;
            self.mix = 0.0;
            self.mixed = 0;
            for (filter, energy) in self.filters.iter_mut().zip(&mut self.energy) {
                let y = filter.next(x);
                *energy += y * y;
            }
            self.left -= 1;
            if self.left == 0 {
                self.left = self.window;
                emit(self.heights());
            }
        }
    }

    /// Closes a window: each band's loudness, boosted, curved so quiet speech still shows, and
    /// smoothed into a bar height.
    fn heights(&mut self) -> [u8; BANDS] {
        let mut out = [0u8; BANDS];
        let bands = self.energy.iter_mut().zip(&self.gain).zip(&mut self.shown).zip(&mut out);
        for (((energy, gain), shown), byte) in bands {
            let rms = (*energy / self.window as f32).sqrt();
            *energy = 0.0;
            let target = (rms * gain).powf(0.65).min(1.0);
            *shown = if target > *shown { *shown + (target - *shown) * ATTACK } else { target.max(*shown * RELEASE) };
            *byte = (*shown * 255.0).round() as u8;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `seconds` of a sine at `freq` Hz, the same on every channel, interleaved.
    fn tone(freq: f32, amp: f32, rate: u32, channels: u16, seconds: f32) -> Vec<f32> {
        let frames = (rate as f32 * seconds) as usize;
        (0..frames)
            .flat_map(|i| {
                let v = amp * (std::f32::consts::TAU * freq * i as f32 / rate as f32).sin();
                std::iter::repeat_n(v, channels as usize)
            })
            .collect()
    }

    fn heights(bands: &mut Bands, audio: &[f32], chunk: usize) -> Vec<[u8; BANDS]> {
        let mut out = Vec::new();
        for c in audio.chunks(chunk) {
            bands.feed(c, |h| out.push(h));
        }
        out
    }

    #[test]
    fn heights_come_fifteen_a_second_however_buffers_are_sized() {
        let mut bands = Bands::new(48_000, 2);
        let out = heights(&mut bands, &tone(440.0, 0.05, 48_000, 2, 1.0), 941);
        assert_eq!(out.len(), 15);
    }

    #[test]
    fn a_low_voice_fills_the_middle_and_a_hiss_the_edges() {
        let settled = |freq: f32| {
            let mut bands = Bands::new(48_000, 1);
            *heights(&mut bands, &tone(freq, 0.1, 48_000, 1, 1.0), 512).last().unwrap()
        };
        let low = settled(150.0);
        let hiss = settled(6000.0);
        assert!(low[0] == 255 && low[BANDS - 1] < 64, "150 Hz: {low:?}");
        assert!(hiss[BANDS - 1] == 255 && hiss[0] < 64, "6 kHz: {hiss:?}");
    }

    #[test]
    fn bars_settle_to_nothing_after_speech_and_survive_bad_samples() {
        let mut bands = Bands::new(16_000, 1);
        let loud = heights(&mut bands, &tone(700.0, 0.05, 16_000, 1, 0.5), 160);
        assert!(loud.last().unwrap()[3] > 200, "700 Hz: {:?}", loud.last());
        let mut quiet = vec![0.0; 32_000];
        quiet[100] = f32::NAN;
        quiet[200] = f32::INFINITY;
        let after = heights(&mut bands, &quiet, 160);
        assert_eq!(after.len(), 30);
        assert_eq!(*after.last().unwrap(), [0; BANDS]);
    }
}
