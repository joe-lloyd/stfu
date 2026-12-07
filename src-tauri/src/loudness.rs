//! How loud the voice is, 60 times a second, for the pill's bars.
//!
//! Each level says where the voice sits between the room's noise and the loudest it has been in
//! the last few seconds, so ordinary speech fills the bars on any microphone and silence leaves
//! them flat. A level rises the moment the voice does and falls over about 100 ms, so the bars
//! jump with each syllable and settle between them. Plain arithmetic on samples: it runs inside
//! the microphone callback, and its tests need no device.

use std::sync::Mutex;

/// Levels per second. Each is one message to the pill, which redraws on it.
pub const PER_SECOND: u32 = 60;
/// Everything below this is cut first: a microphone's DC offset, mains hum and desk rumble are
/// not voice, and left in they hold the noise estimate up.
const LOW_CUT: f32 = 100.0;
/// How far above the room's noise a sound must be before the bars rise. A room's own levels sit
/// up to about 4 dB over its quietest moment; at 3 dB the bars flickered in silence.
const MARGIN_DB: f32 = 4.0;
/// The loudness range the bars span, from the margin to full height: at least this, so a voice
/// only 10 dB over a noisy room still fills half the bars...
const MIN_SPAN_DB: f32 = 8.0;
/// ...and at most this, so in a very quiet room ordinary speech still reaches the top.
const MAX_SPAN_DB: f32 = 40.0;
/// How fast the loudest of late fades, per level: 6 dB a second, so a shout shrinks the bars for
/// a moment, not for the rest of the take.
const PEAK_FALL_DB: f32 = 6.0 / PER_SECOND as f32;
/// How much of its height a bar keeps per level when the voice drops: halves in about 70 ms.
const RELEASE: f32 = 0.85;
/// The noise is the quietest level of the last `SLOTS` quarter seconds: long enough to always
/// take in a pause between words, short enough to follow a fan switching on.
const SLOT: u32 = PER_SECOND / 4;
const SLOTS: usize = 8;
/// Mean square below which a level is digital silence, as microphones send while starting up.
/// It says nothing about the room, so it is left out of the noise estimate.
const SILENCE: f32 = 1e-10;
/// Levels after the stream opens, and after any digital silence, that are kept out of the noise
/// estimate and the loudest of late: 150 ms. A microphone starts with the tail of a fade, then
/// zeros, then fades in, and those fades sit 20 to 50 dB under the room. Learned as the noise,
/// they made the room itself look loud and held the bars at full height for the first 2 s.
const SETTLE: u32 = PER_SECOND * 3 / 20;

/// The noise estimate's history, carried from one take to the next as if the takes were one
/// recording: a take that starts mid-word shows it at once, and the history still ages out after
/// 2 s of recording however that is split into takes, so short takes in a louder room or on a
/// noisier microphone learn the new noise as one long take does.
///
/// With nothing learned yet, the first take after launch, the bars stay flat while the microphone
/// settles, then the first sound sets the estimate: a take that opens mid-word shows from the
/// first pause between syllables on.
#[derive(Default)]
pub struct Memory(Mutex<Option<History>>);

impl Memory {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn get(&self) -> History {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(History::EMPTY)
    }

    fn set(&self, history: History) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(history);
    }
}

#[derive(Clone, Copy)]
struct History {
    /// The quietest level of each of the last `SLOTS` quarter seconds, oldest first.
    quietest: [f32; SLOTS],
    /// The quietest level of the current quarter second so far, and how many levels it holds.
    slot: f32,
    in_slot: u32,
}

impl History {
    const EMPTY: Self = Self { quietest: [f32::INFINITY; SLOTS], slot: f32::INFINITY, in_slot: 0 };

    /// Takes in a level and returns the noise: the quietest level of the last 2 s.
    fn add(&mut self, db: f32) -> f32 {
        self.slot = self.slot.min(db);
        self.in_slot += 1;
        if self.in_slot == SLOT {
            self.quietest.rotate_left(1);
            self.quietest[SLOTS - 1] = std::mem::replace(&mut self.slot, f32::INFINITY);
            self.in_slot = 0;
        }
        self.floor()
    }

    /// The noise as learned so far, infinite with nothing learned.
    fn floor(&self) -> f32 {
        self.quietest.iter().fold(self.slot, |a, &b| a.min(b))
    }
}

/// A high-pass filter: the RBJ cookbook biquad with Q = 1/√2, so no bump at the corner.
struct LowCut {
    b0: f32,
    b1: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl LowCut {
    fn new(rate: u32) -> Self {
        let w0 = std::f32::consts::TAU * LOW_CUT / rate as f32;
        let (alpha, c) = (w0.sin() / std::f32::consts::SQRT_2, w0.cos());
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + c) / 2.0 / a0,
            b1: -(1.0 + c) / a0,
            a1: -2.0 * c / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn next(&mut self, x: f32) -> f32 {
        // b2 equals b0 for a high-pass.
        let y = self.b0 * (x + self.x2) + self.b1 * self.x1 - self.a1 * self.y1 - self.a2 * self.y2;
        // In digital silence the output decays into subnormal floats, which are slow on x86.
        let y = if y.abs() < 1e-20 { 0.0 } else { y };
        (self.x2, self.x1, self.y2, self.y1) = (self.x1, x, self.y1, y);
        y
    }
}

/// Turns interleaved microphone samples into levels, by sample count rather than wall clock, so
/// the pill gets an even 60 a second however the device sizes its buffers.
pub struct Loudness<'a> {
    channels: usize,
    /// Frames, one sample per channel, per level.
    hop: usize,
    left: usize,
    /// The current frame's samples summed so far, and how many there are.
    mix: f32,
    mixed: usize,
    low_cut: LowCut,
    /// Sum of squares over the current hop.
    power: f32,
    noise: History,
    peak: f32,
    shown: f32,
    /// Levels left until the microphone has settled (`SETTLE`).
    settling: u32,
    memory: &'a Memory,
}

impl<'a> Loudness<'a> {
    pub fn new(rate: u32, channels: u16, memory: &'a Memory) -> Self {
        let hop = (rate / PER_SECOND).max(1) as usize;
        Self {
            channels: channels.max(1) as usize,
            hop,
            left: hop,
            mix: 0.0,
            mixed: 0,
            low_cut: LowCut::new(rate),
            power: 0.0,
            noise: memory.get(),
            peak: f32::NEG_INFINITY,
            shown: 0.0,
            settling: SETTLE,
            memory,
        }
    }

    /// Takes the next samples and calls `emit` with each level that is now complete, oldest
    /// first, from 0 (nothing above the room's noise) to 255 (full height).
    pub fn feed(&mut self, data: &[f32], mut emit: impl FnMut(u8)) {
        for &sample in data {
            self.mix += if sample.is_finite() { sample } else { 0.0 };
            self.mixed += 1;
            if self.mixed < self.channels {
                continue;
            }
            let x = self.low_cut.next(self.mix / self.channels as f32);
            self.mix = 0.0;
            self.mixed = 0;
            self.power += x * x;
            self.left -= 1;
            if self.left == 0 {
                self.left = self.hop;
                emit(self.level());
            }
        }
    }

    /// Closes a hop: its loudness placed between the noise and the loudest of late.
    fn level(&mut self) -> u8 {
        let power = std::mem::take(&mut self.power) / self.hop as f32;
        let target = if power < SILENCE {
            self.settling = SETTLE;
            0.0
        } else {
            let db = 10.0 * power.log10();
            // While the microphone settles, measure against what is known without learning from it.
            let (floor, peak) = if self.settling > 0 {
                self.settling -= 1;
                (self.noise.floor(), self.peak.max(db))
            } else {
                self.peak = db.max(self.peak - PEAK_FALL_DB);
                (self.noise.add(db), self.peak)
            };
            if floor.is_finite() {
                let span = (peak - floor - MARGIN_DB).clamp(MIN_SPAN_DB, MAX_SPAN_DB);
                // The square root lifts quiet speech, which sits low in the span, into plain view.
                ((db - floor - MARGIN_DB) / span).clamp(0.0, 1.0).sqrt()
            } else {
                0.0
            }
        };
        self.shown = if target > self.shown { target } else { target.max(self.shown * RELEASE) };
        (self.shown * 255.0).round() as u8
    }
}

/// A take ends when its stream is dropped: the noise history it learned, down to the last
/// part-filled quarter second, goes on to the next take.
impl Drop for Loudness<'_> {
    fn drop(&mut self) {
        self.memory.set(self.noise);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// `seconds` of a sine at `freq` Hz, mono, like a held vowel.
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

    /// Plays `parts` one after another over the room's hiss, and returns every level.
    fn levels(memory: &Memory, parts: &[Vec<f32>]) -> Vec<u8> {
        let audio: Vec<f32> = parts.concat();
        let room = hiss(0.001, audio.len() as f32 / RATE as f32 + 1.0);
        let mut loudness = Loudness::new(RATE, 1, memory);
        let mut out = Vec::new();
        for (i, chunk) in audio.chunks(512).enumerate() {
            let noisy: Vec<f32> = chunk.iter().zip(&room[i * 512..]).map(|(a, b)| a + b).collect();
            loudness.feed(&noisy, |l| out.push(l));
        }
        out
    }

    #[test]
    fn levels_come_sixty_a_second_however_buffers_are_sized() {
        let memory = Memory::default();
        let mut loudness = Loudness::new(RATE, 2, &memory);
        let stereo: Vec<f32> = tone(440.0, 0.05, 1.0).iter().flat_map(|&s| [s, s]).collect();
        let mut count = 0;
        for c in stereo.chunks(941) {
            loudness.feed(c, |_| count += 1);
        }
        assert_eq!(count, 60);
    }

    #[test]
    fn the_bars_rise_within_one_level_of_the_voice() {
        // Half a second of room, then a vowel: the first level that takes it in shows it.
        let out = levels(&Memory::default(), &[hiss(0.0, 0.5), tone(200.0, 0.05, 0.5)]);
        assert!(out[..30].iter().all(|&l| l == 0), "the room alone: {:?}", &out[..30]);
        assert!(out[30] >= 200, "the vowel's first level: {:?}", &out[28..34]);
    }

    #[test]
    fn a_quiet_voice_fills_the_bars_like_a_loud_one() {
        // 0.01 is a voice only 22 dB above the room.
        for amp in [0.01, 0.5] {
            let out = levels(&Memory::default(), &[hiss(0.0, 0.5), tone(200.0, amp, 0.5)]);
            assert!(out[31..60].iter().all(|&l| l >= 240), "amplitude {amp}: {:?}", &out[30..60]);
        }
    }

    #[test]
    fn a_voice_barely_over_a_noisy_room_still_shows() {
        // Spoken low, about 8 dB over the room: the bars must still plainly move.
        let out = levels(&Memory::default(), &[hiss(0.0, 1.0), tone(200.0, 0.002, 0.5)]);
        let mut voice = out[65..90].to_vec();
        voice.sort_unstable();
        assert!(voice[voice.len() / 2] >= 100, "{:?}", &out[60..90]);
    }

    #[test]
    fn the_bars_fall_between_words_and_stay_flat_in_silence() {
        let out = levels(&Memory::default(), &[hiss(0.0, 0.5), tone(200.0, 0.05, 0.5), hiss(0.0, 2.0)]);
        // About 70 ms to half height, then flat.
        assert!((100..=160).contains(&out[64]), "5 levels after the word: {:?}", &out[58..70]);
        assert!(out[100..].iter().all(|&l| l == 0), "{:?}", &out[100..]);
    }

    #[test]
    fn hum_and_a_dc_offset_do_not_lift_the_bars() {
        let hum: Vec<f32> = tone(50.0, 0.02, 3.0).iter().map(|s| s + 0.05).collect();
        let out = levels(&Memory::default(), std::slice::from_ref(&hum));
        assert!(out[60..].iter().all(|&l| l < 30), "{:?}", &out[60..]);
        // And a voice over that hum still shows.
        let voiced: Vec<f32> = tone(200.0, 0.05, 0.5).iter().zip(&hum).map(|(a, b)| a + b).collect();
        let out = levels(&Memory::default(), &[hum, voiced]);
        assert!(out[200] >= 200, "{:?}", &out[180..200]);
    }

    #[test]
    fn a_take_that_starts_mid_word_shows_it_at_once() {
        let memory = Memory::default();
        levels(&memory, &[hiss(0.0, 1.0), tone(200.0, 0.05, 0.5)]);
        // The next take starts with the voice already going: no room to learn the noise from.
        let out = levels(&memory, &[tone(200.0, 0.05, 0.5)]);
        assert!(out[0] >= 200, "{:?}", &out[..5]);
    }

    #[test]
    fn the_first_take_after_launch_shows_speech_from_its_first_pause() {
        // Syllables from the very first sample, with nothing learned: 150 ms of voice, 80 ms of
        // room. The first syllable sets the noise estimate; the second shows in full.
        let syllables: Vec<Vec<f32>> =
            (0..4).flat_map(|_| [tone(200.0, 0.05, 0.15), hiss(0.0, 0.08)]).collect();
        let out = levels(&Memory::default(), &syllables);
        assert!(out[16..22].iter().all(|&l| l >= 240), "second syllable: {:?}", &out[..30]);
    }

    #[test]
    fn short_takes_in_a_louder_room_learn_its_noise() {
        let memory = Memory::default();
        levels(&memory, &[hiss(0.0, 2.0)]);
        // Then the room gets louder, and each take is a second long.
        let louder = || {
            let mut loudness = Loudness::new(RATE, 1, &memory);
            let mut out = Vec::new();
            loudness.feed(&hiss(0.02, 1.0), |l| out.push(l));
            out
        };
        let first = louder();
        assert!(first[..5].iter().any(|&l| l > 100), "the louder room at first: {:?}", &first[..5]);
        louder();
        louder();
        let fourth = louder();
        assert!(fourth.iter().all(|&l| l == 0), "after 3 s of the louder room: {fourth:?}");
    }

    #[test]
    fn takes_of_any_length_add_up_to_the_noise_history() {
        let memory = Memory::default();
        levels(&memory, &[hiss(0.0, 2.0)]);
        // Nine takes of 0.4 s in a room 30 dB louder, the first 150 ms of each the microphone
        // settling: over 2 s learned in all, though none fills two slots.
        let louder = || {
            let mut loudness = Loudness::new(RATE, 1, &memory);
            let mut out = Vec::new();
            loudness.feed(&hiss(0.02, 0.4), |l| out.push(l));
            out
        };
        for _ in 0..9 {
            louder();
        }
        let next = louder();
        assert!(next.iter().all(|&l| l == 0), "after 2 s of the louder room: {next:?}");
    }

    #[test]
    fn the_microphone_starting_up_does_not_lift_the_bars() {
        // As a laptop microphone opens: the tail of a fade 30 dB under the room, zeros, a 30 ms
        // fade in, then the room. Learned as the noise, the fades held the bars up for 2 s.
        let memory = Memory::default();
        for take in 0..3 {
            let mut audio = hiss(0.000_03, 0.05);
            audio.extend(vec![0.0; RATE as usize / 10]);
            let fade = hiss(0.001, 0.03);
            let n = fade.len() as f32;
            audio.extend(fade.iter().enumerate().map(|(i, s)| s * i as f32 / n));
            audio.extend(hiss(0.001, 1.5));
            let mut loudness = Loudness::new(RATE, 1, &memory);
            let mut out = Vec::new();
            for chunk in audio.chunks(512) {
                loudness.feed(chunk, |l| out.push(l));
            }
            assert!(out.iter().all(|&l| l == 0), "take {take}: {out:?}");
        }
    }

    #[test]
    fn digital_silence_and_bad_samples_do_no_harm() {
        let memory = Memory::default();
        let mut loudness = Loudness::new(RATE, 1, &memory);
        let mut out = Vec::new();
        // A microphone starting up sends zeros, then the room.
        let mut audio = vec![0.0; RATE as usize / 2];
        audio.extend(hiss(0.001, 1.0));
        audio[RATE as usize] = f32::NAN;
        audio[RATE as usize + 7] = f32::INFINITY;
        loudness.feed(&audio, |l| out.push(l));
        assert!(out.iter().all(|&l| l == 0), "{out:?}");
    }
}
