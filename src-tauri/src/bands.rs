//! The pill's equalizer: the shape of the voice across eight frequency bands, 15 times a second.
//! The bars show the shape, not the volume: each band is measured against the loudest band of
//! the last second or so, so speech fills the bars at any voice or microphone level, and a noise
//! gate keeps the room's hiss flat. Plain arithmetic on samples, so it runs inside the microphone
//! callback and its tests need no device.

/// Frequency bands. The pill draws the lowest in its centre and mirrors the rest outwards.
pub const BANDS: usize = 8;
/// Band heights per second. Each set is one message that wakes the pill's page and redraws it.
const PER_SECOND: u32 = 15;
/// Band centres in Hz, log-spaced from the pitch of a deep voice to the hiss of an "s".
const CENTRES: [f32; BANDS] = [150.0, 254.0, 430.0, 729.0, 1235.0, 2091.0, 3542.0, 6000.0];
/// Bandwidth of each filter: about two thirds of an octave, so neighbouring bands just meet.
const Q: f32 = 1.9;
/// Boost per band in dB. A voice carries less energy the higher the band; these even its bands
/// out, so the high ones still show (measured on recorded speech).
const GAIN_DB: [f32; BANDS] = [24.7, 25.7, 27.2, 28.4, 32.0, 35.4, 38.2, 38.9];
/// How much of the loudest band of late fills a bar: below 1, so the loudest moments reach the top.
const FILL: f32 = 0.8;
/// How much of that loudest band is remembered from one step to the next: it fades by half in
/// about 0.9 s, so after a loud word the bars soon fill again for quieter speech.
const FADE: f32 = 0.95;
/// How much louder than the room's noise a step must be to count as sound picked up: 10 dB.
const GATE: f32 = 10.0;
/// How fast the estimate of the room's noise creeps up per step when nothing is quieter: about
/// 2 dB a second, so it follows a fan switching on but stays at the floor between words.
const NOISE_RISE: f32 = 1.03;
/// Mean square below which a step is digital silence, as microphones send while starting up.
const SILENCE: f32 = 1e-9;
/// How far a bar moves towards a taller target in one step.
const ATTACK: f32 = 0.6;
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
    /// The current step's sum of squared samples, all bands together.
    power: f32,
    filters: [BandPass; BANDS],
    energy: [f32; BANDS],
    gain: [f32; BANDS],
    /// The room's noise as a mean square, learned from the quietest steps; infinite until the
    /// first step with sound.
    noise: f32,
    /// The loudest band of late, which fills a bar.
    loudest: f32,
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
            power: 0.0,
            filters: CENTRES.map(|centre| BandPass::new(centre, rate)),
            energy: [0.0; BANDS],
            gain: GAIN_DB.map(|db| 10f32.powf(db / 20.0)),
            noise: f32::INFINITY,
            loudest: 0.0,
            shown: [0.0; BANDS],
        }
    }

    /// Takes the next samples and calls `emit` with each set of heights that is now complete,
    /// oldest first: one byte per band, lowest band first, from 0 for nothing picked up to 255
    /// for a full bar.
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
            self.power += x * x;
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

    /// Closes a window: each band's loudness, boosted and curved, measured against the loudest
    /// band of late, and smoothed into a bar height. Steps the noise gate keeps out go to zero.
    fn heights(&mut self) -> [u8; BANDS] {
        let window = self.window as f32;
        let power = self.power / window;
        self.power = 0.0;
        // The noise follows the quietest steps down at once and creeps up slowly, so it settles
        // at the floor between words. Digital silence says nothing about the room.
        let live = power > SILENCE;
        if live {
            self.noise = if power < self.noise { power } else { self.noise * NOISE_RISE };
        }
        let picked_up = live && power > self.noise * GATE;

        let mut level = [0f32; BANDS];
        for ((energy, gain), level) in self.energy.iter_mut().zip(&self.gain).zip(&mut level) {
            *level = ((*energy / window).sqrt() * gain).powf(0.65);
            *energy = 0.0;
        }
        let loudest = level.iter().fold(0f32, |a, &b| a.max(b));
        if picked_up {
            self.loudest = if loudest > self.loudest { loudest } else { loudest.max(self.loudest * FADE) };
        }
        let full = self.loudest * FILL;

        let mut out = [0u8; BANDS];
        for ((level, shown), byte) in level.iter().zip(&mut self.shown).zip(&mut out) {
            let target = if picked_up && full > 0.0 { (level / full).min(1.0) } else { 0.0 };
            *shown = if target > *shown { *shown + (target - *shown) * ATTACK } else { target.max(*shown * RELEASE) };
            *byte = (*shown * 255.0).round() as u8;
        }
        out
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

    /// `seconds` of white noise, like a quiet room through a laptop microphone.
    fn hiss(amp: f32, seconds: f32) -> Vec<f32> {
        let mut state = 0x2545_f491_u32;
        let n = (RATE as f32 * seconds) as usize;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                amp * (state as f32 / u32::MAX as f32 * 2.0 - 1.0)
            })
            .collect()
    }

    /// Adds `b` on top of `a`, sample by sample.
    fn mixed(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(x, y)| x + y).collect()
    }

    fn heights(bands: &mut Bands, audio: &[f32]) -> Vec<[u8; BANDS]> {
        let mut out = Vec::new();
        for c in audio.chunks(512) {
            bands.feed(c, |h| out.push(h));
        }
        out
    }

    /// A tone after a moment of the room's hiss, as a word after the hotkey goes down: the bars
    /// it settles on.
    fn settled(freq: f32, amp: f32) -> [u8; BANDS] {
        let mut bands = Bands::new(RATE, 1);
        let mut audio = hiss(0.001, 0.5);
        audio.extend(mixed(&tone(freq, amp, 1.0), &hiss(0.001, 1.0)));
        *heights(&mut bands, &audio).last().unwrap()
    }

    #[test]
    fn heights_come_fifteen_a_second_however_buffers_are_sized() {
        let mut bands = Bands::new(48_000, 2);
        let stereo: Vec<f32> = tone(440.0, 0.05, 1.0).iter().flat_map(|&s| [s, s]).collect();
        let mut count = 0;
        for c in stereo.chunks(941) {
            bands.feed(c, |_| count += 1);
        }
        assert_eq!(count, 15);
    }

    #[test]
    fn a_low_voice_fills_the_middle_and_a_hiss_the_edges() {
        let low = settled(150.0, 0.1);
        let high = settled(6000.0, 0.1);
        assert!(low[0] == 255 && low[BANDS - 1] < 100, "150 Hz: {low:?}");
        assert!(high[BANDS - 1] == 255 && high[0] < 100, "6 kHz: {high:?}");
    }

    #[test]
    fn a_quiet_voice_fills_the_bars_like_a_loud_one() {
        assert_eq!(settled(700.0, 0.005)[3], 255);
        assert_eq!(settled(700.0, 0.5)[3], 255);
    }

    #[test]
    fn the_rooms_hiss_stays_flat_even_after_a_silent_start() {
        let mut bands = Bands::new(RATE, 1);
        let mut audio = vec![0.0; RATE as usize / 3];
        audio.extend(hiss(0.002, 2.0));
        let out = heights(&mut bands, &audio);
        assert!(out.iter().all(|h| *h == [0; BANDS]), "{out:?}");
    }

    #[test]
    fn bars_settle_flat_after_speech_and_survive_bad_samples() {
        let mut bands = Bands::new(RATE, 1);
        let mut audio = hiss(0.001, 0.5);
        audio.extend(mixed(&tone(700.0, 0.05, 0.5), &hiss(0.001, 0.5)));
        let mut after = hiss(0.001, 2.0);
        after[100] = f32::NAN;
        after[200] = f32::INFINITY;
        audio.extend(after);
        let out = heights(&mut bands, &audio);
        assert_eq!(out[14][3], 255, "{:?}", out[14]);
        assert_eq!(*out.last().unwrap(), [0; BANDS]);
    }
}
