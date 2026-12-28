//! How loud the voice is, 60 times a second, for the pill's bars.
//!
//! Only the voice counts: RNNoise, a small speech-trained noise suppressor, takes music, fans and
//! clatter out of a copy of the signal first, and the bars follow what is left. Each level says
//! where that voice sits between the room's noise and the loudest it has been in the last few
//! seconds, so ordinary speech fills the bars on any microphone and silence or music leaves them
//! flat. A level rises the moment the voice does and falls over about 100 ms, so the bars jump
//! with each syllable and settle between them. It runs inside the microphone callback, the same
//! on every platform, and its tests need no device. The recording itself is left untouched.

use nnnoiseless::DenoiseState;
use std::sync::Mutex;

/// Levels per second. Each is one message to the pill, which redraws on it.
pub const PER_SECOND: u32 = 60;
/// Everything below this is cut first: a microphone's DC offset, mains hum and desk rumble are
/// not voice, and left in they hold the noise estimate up.
const LOW_CUT: f32 = 100.0;
/// How far above the room's noise the voice must be before the bars rise. RNNoise already takes
/// the room out, so this only needs to cover what it lets through: on real takes, 2 dB kept the
/// bars as high for speech as before RNNoise and halved them when no one spoke.
const MARGIN_DB: f32 = 2.0;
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
/// RNNoise hands back each frame up to about 20 ms after its input arrived (one frame filling,
/// one frame of delay), so the voice of the first two levels after settling can still be the
/// start-up's. Those are kept out of the loudest of late as well.
const VOICE_LAG: u32 = 2;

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

/// RNNoise works on 10 ms frames at 48 kHz only.
const VOICE_RATE: u32 = 48_000;
const VOICE_FRAME: usize = DenoiseState::FRAME_SIZE;

/// The voice alone: the microphone's signal resampled to 48 kHz and run through RNNoise.
/// Measured on real takes with music playing, music between sentences was as loud as quiet speech
/// at the microphone (-38 to -45 dB) and 15 to 40 dB quieter after RNNoise, while the voice lost
/// under 2 dB. It costs about 2 ms of one core per second of audio.
struct Voice {
    denoise: Box<DenoiseState<'static>>,
    /// Microphone samples per 48 kHz sample.
    step: f32,
    /// Where the next 48 kHz sample falls past the previous microphone sample, in samples.
    at: f32,
    previous: f32,
    frame: Vec<f32>,
    out: Vec<f32>,
    /// Sum of squares of the voice that came out since the last level, and how many samples.
    power: f32,
    count: usize,
    /// The last level's voice, for a level in which no frame came out.
    last: f32,
}

impl Voice {
    fn new(rate: u32) -> Self {
        Self {
            denoise: DenoiseState::new(),
            // A rate of 0 would never move past a sample.
            step: rate.max(1) as f32 / VOICE_RATE as f32,
            at: 0.0,
            previous: 0.0,
            frame: Vec::with_capacity(VOICE_FRAME),
            out: vec![0.0; VOICE_FRAME],
            power: 0.0,
            count: 0,
            last: 0.0,
        }
    }

    /// Takes the next microphone sample, resampling by straight lines between samples: plenty for
    /// a level, and no filter to tune per device.
    fn push(&mut self, x: f32) {
        while self.at < 1.0 {
            let y = self.previous + (x - self.previous) * self.at;
            // RNNoise expects 16-bit sample values.
            self.frame.push(y * 32768.0);
            if self.frame.len() == VOICE_FRAME {
                self.denoise.process_frame(&mut self.out, &self.frame);
                self.frame.clear();
                for &v in &self.out {
                    let v = v / 32768.0;
                    self.power += if v.is_finite() { v * v } else { 0.0 };
                }
                self.count += VOICE_FRAME;
            }
            self.at += self.step;
        }
        self.at -= 1.0;
        self.previous = x;
    }

    /// The voice's mean square since the last call.
    fn take(&mut self) -> f32 {
        if self.count > 0 {
            self.last = std::mem::take(&mut self.power) / std::mem::take(&mut self.count) as f32;
        }
        self.last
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
    voice: Voice,
    peak: f32,
    shown: f32,
    /// Levels left until the microphone has settled (`SETTLE`).
    settling: u32,
    /// Levels left until the voice that RNNoise hands back is past the start-up too.
    voice_settling: u32,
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
            voice: Voice::new(rate),
            peak: f32::NEG_INFINITY,
            shown: 0.0,
            settling: SETTLE,
            voice_settling: SETTLE + VOICE_LAG,
            memory,
        }
    }

    /// Takes the next samples and calls `emit` with each level that is now complete, oldest
    /// first, from 0 (nothing above the room's noise) to 255 (full height).
    pub fn feed(&mut self, data: &[f32], mut emit: impl FnMut(u8)) {
        for &sample in data {
            // Kept to full scale as well: from a wild value the filters make infinities, and with one
            // of those RNNoise's FFT is undefined behaviour.
            self.mix += if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 };
            self.mixed += 1;
            if self.mixed < self.channels {
                continue;
            }
            let x = self.low_cut.next(self.mix / self.channels as f32);
            self.mix = 0.0;
            self.mixed = 0;
            self.power += x * x;
            self.voice.push(x);
            self.left -= 1;
            if self.left == 0 {
                self.left = self.hop;
                emit(self.level());
            }
        }
    }

    /// Closes a hop: the voice's loudness placed between the room's noise, learned from the whole
    /// signal, and the voice's loudest of late. Music and noise that RNNoise removed fall below
    /// the room's noise, so they leave the bars flat.
    fn level(&mut self) -> u8 {
        let power = std::mem::take(&mut self.power) / self.hop as f32;
        let voice = self.voice.take();
        let target = if power < SILENCE {
            self.settling = SETTLE;
            self.voice_settling = SETTLE + VOICE_LAG;
            0.0
        } else {
            let room = 10.0 * power.log10();
            let db = 10.0 * voice.max(SILENCE).log10();
            // While the microphone settles, measure against what is known without learning from it.
            let floor = if self.settling > 0 {
                self.settling -= 1;
                self.noise.floor()
            } else {
                self.noise.add(room)
            };
            let peak = if self.voice_settling > 0 {
                self.voice_settling -= 1;
                self.peak.max(db)
            } else {
                self.peak = db.max(self.peak - PEAK_FALL_DB);
                self.peak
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
    use proptest::{collection::vec, prelude::*, sample::Index};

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

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn levels_do_not_depend_on_how_the_device_cuts_its_buffers(
            samples in vec(prop_oneof![9 => -1.0f32..1.0, 1 => any::<f32>()], 0..6000),
            cuts in vec(any::<Index>(), 0..6),
            channels in 1u16..4,
            rate in prop::sample::select(vec![8_000u32, 16_000, 44_100, 48_000, 192_000]),
        ) {
            let feed = |buffers: Vec<&[f32]>| {
                let memory = Memory::default();
                let mut loudness = Loudness::new(rate, channels, &memory);
                let mut levels = Vec::new();
                buffers.iter().for_each(|buffer| loudness.feed(buffer, |level| levels.push(level)));
                levels
            };
            let mut ends: Vec<usize> = cuts.iter().map(|cut| cut.index(samples.len() + 1)).chain([0, samples.len()]).collect();
            ends.sort();
            let whole = feed(vec![&samples]);
            prop_assert_eq!(whole.len(), samples.len() / channels as usize / (rate / PER_SECOND) as usize);
            prop_assert_eq!(feed(ends.windows(2).map(|w| &samples[w[0]..w[1]]).collect()), whole);
        }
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
    fn the_bars_rise_within_two_levels_of_the_voice() {
        // Half a second of room, then a vowel: RNNoise holds back one 10 ms frame, so the level
        // after the first that takes it in shows it.
        let out = levels(&Memory::default(), &[hiss(0.0, 0.5), tone(200.0, 0.05, 0.5)]);
        assert!(out[..30].iter().all(|&l| l == 0), "the room alone: {:?}", &out[..30]);
        assert!(out[31] >= 200, "the vowel's first levels: {:?}", &out[28..34]);
    }

    #[test]
    fn the_voice_shows_at_any_microphone_rate() {
        // Windows microphones often run at 44.1 kHz and headsets at 16 kHz; RNNoise takes 48 kHz.
        for rate in [8_000, 16_000, 44_100, 48_000, 96_000] {
            let at = |f: f32, amp: f32, from: f32, to: f32| {
                let n = |t: f32| (rate as f32 * t) as usize;
                (n(from)..n(to)).map(move |i| amp * (std::f32::consts::TAU * f * i as f32 / rate as f32).sin())
            };
            let mut state = 0x2545_f491_u32;
            let audio: Vec<f32> = at(0.0, 0.0, 0.0, 1.0)
                .chain(at(200.0, 0.05, 1.0, 1.5))
                .chain(at(0.0, 0.0, 1.5, 3.0))
                .map(|s| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    s + 0.001 * (state as f32 / u32::MAX as f32 * 2.0 - 1.0)
                })
                .collect();
            let memory = Memory::default();
            let mut loudness = Loudness::new(rate, 1, &memory);
            let mut out = Vec::new();
            for chunk in audio.chunks(441) {
                loudness.feed(chunk, |l| out.push(l));
            }
            assert_eq!(out.len(), 180, "{rate} Hz");
            assert!(out[..60].iter().all(|&l| l == 0), "{rate} Hz, the room: {:?}", &out[..60]);
            assert!(out[62..90].iter().all(|&l| l >= 200), "{rate} Hz, the voice: {:?}", &out[58..90]);
            // At 8 kHz RNNoise leaves a trace of the room for a few levels: 1% of the bars.
            assert!(out[120..].iter().all(|&l| l <= 3), "{rate} Hz, after: {:?}", &out[120..]);
        }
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
        assert!(out[1] >= 200, "{:?}", &out[..5]);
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
    fn a_loud_start_up_click_does_not_shrink_the_speech_after_it() {
        // A loud burst ending just as the microphone settles at 150 ms. RNNoise hands it back
        // 10 ms late, after settling; counted as the loudest of late, it made the quieter speech
        // that follows look small.
        let out = levels(
            &Memory::default(),
            &[hiss(0.0, 0.1), tone(200.0, 0.5, 0.05), hiss(0.0, 0.15), tone(200.0, 0.01, 0.5)],
        );
        assert!(out[22..45].iter().all(|&l| l >= 240), "{:?}", &out[15..45]);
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
