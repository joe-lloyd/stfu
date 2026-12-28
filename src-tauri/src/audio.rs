//! Microphone capture on a dedicated thread. `cpal::Stream` is not guaranteed to be `Send`,
//! so the stream lives on its own thread and is driven by commands over a channel.

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::loudness::{Loudness, Memory};

pub const TARGET_RATE: u32 = 16_000;

enum Cmd {
    Start(Sender<Level>),
    Stop(Sender<Result<Vec<u8>>>),
}

#[derive(Clone)]
pub struct Recorder {
    tx: Sender<Cmd>,
}

impl Recorder {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<Cmd>();
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || audio_thread(rx))
            .expect("spawn audio thread");
        Self { tx }
    }

    /// Starts capturing. The pill's levels (loudness.rs), 60 a second, arrive on the returned
    /// receiver, oldest first.
    pub fn start(&self) -> Result<Receiver<Level>> {
        let (ltx, lrx) = mpsc::channel();
        self.tx.send(Cmd::Start(ltx)).map_err(|_| anyhow!("audio thread gone"))?;
        Ok(lrx)
    }

    /// Stops capturing and returns a 16 kHz mono 16-bit WAV.
    pub fn stop(&self) -> Result<Vec<u8>> {
        let (rtx, rrx) = mpsc::channel();
        self.tx.send(Cmd::Stop(rtx)).map_err(|_| anyhow!("audio thread gone"))?;
        rrx.recv().map_err(|_| anyhow!("audio thread gone"))?
    }
}

struct Active {
    /// Keeps the input running until dropped: the microphone's stream, or a test recording.
    _input: Box<dyn std::any::Any>,
    samples: Arc<Mutex<Vec<f32>>>,
    rate: u32,
    channels: u16,
}

static CAPTURING: AtomicBool = AtomicBool::new(false);

/// True while a dictation has the microphone open.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn capturing() -> bool {
    CAPTURING.load(Ordering::SeqCst)
}

fn audio_thread(rx: Receiver<Cmd>) {
    let mut active: Option<Active> = None;
    while let Ok(cmd) = rx.recv() {
        handle(cmd, &mut active);
        CAPTURING.store(active.is_some(), Ordering::SeqCst);
    }
}

fn handle(cmd: Cmd, active: &mut Option<Active>) {
    match cmd {
        Cmd::Start(levels_tx) => {
            *active = None; // drop any previous stream
            match start_stream(levels_tx) {
                Ok(a) => *active = Some(a),
                Err(e) => log::error!("could not start microphone: {e:#}"),
            }
        }
        Cmd::Stop(reply) => {
            let result = match active.take() {
                Some(a) => {
                    let samples = std::mem::take(&mut *a.samples.lock().unwrap());
                    encode_wav(&samples, a.rate, a.channels)
                }
                None => Err(anyhow!("microphone was not recording")),
            };
            let _ = reply.send(result);
        }
    }
}

/// One level for the pill: when it was measured, in ms since the Unix epoch, and how loud the
/// voice was then, from 0 (only the room) to 255 (full height).
pub type Level = (u64, u8);

/// The room's noise, learned in one take and carried into the next.
static NOISE: Memory = Memory::new();

fn start_stream(levels_tx: Sender<Level>) -> Result<Active> {
    let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(48_000 * 30)));
    let sink = samples.clone();
    let make = move |rate, channels| {
        let mut loudness = Loudness::new(rate, channels, &NOISE);
        move |data: &[f32]| {
            sink.lock().unwrap().extend_from_slice(data);
            loudness.feed(data, |level| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
                let _ = levels_tx.send((now.as_millis() as u64, level));
            });
        }
    };
    #[cfg(debug_assertions)]
    if let Some(path) = test_take::recording() {
        let (input, rate, channels) = test_take::play(&path, make)?;
        return Ok(Active { _input: Box::new(input), samples, rate, channels });
    }
    let (stream, rate, channels) = open_input_with(make)?;
    Ok(Active { _input: Box::new(stream), samples, rate, channels })
}

/// Development builds only: `STFU_TEST_TAKE=speech.wav` plays that file into each take instead
/// of the microphone, at the pace a microphone would deliver it, so the pill can be checked end
/// to end without anyone talking. lib.rs starts and ends the take on its own.
#[cfg(debug_assertions)]
pub mod test_take {
    use anyhow::{Context, Result};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// Frames per callback, as a microphone at 48 kHz commonly delivers them.
    const CHUNK: usize = 512;

    pub fn recording() -> Option<PathBuf> {
        std::env::var_os("STFU_TEST_TAKE").map(PathBuf::from)
    }

    /// How often the test take presses the switch key: `STFU_TEST_SWITCH`, 0 when unset.
    pub fn presses() -> u32 {
        std::env::var("STFU_TEST_SWITCH").ok().and_then(|n| n.parse().ok()).unwrap_or(0)
    }

    /// `STFU_TEST_LET_GO`: the test take lets go of the hotkey, so it is processed, instead of
    /// being cancelled.
    pub fn let_go() -> bool {
        std::env::var_os("STFU_TEST_LET_GO").is_some()
    }

    /// The recording's length.
    pub fn length() -> Option<Duration> {
        let reader = hound::WavReader::open(recording()?).ok()?;
        Some(Duration::from_secs_f64(reader.duration() as f64 / reader.spec().sample_rate as f64))
    }

    /// Stops the playback when dropped, as dropping a microphone stream stops it.
    pub struct Playing(Arc<AtomicBool>);

    impl Drop for Playing {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    pub fn play<F: FnMut(&[f32]) + Send + 'static>(
        path: &PathBuf,
        make: impl FnOnce(u32, u16) -> F,
    ) -> Result<(Playing, u32, u16)> {
        let mut reader = hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
        let spec = reader.spec();
        let samples: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
            hound::SampleFormat::Int => {
                let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
                reader.samples::<i32>().map(|s| s.map(|s| s as f32 / scale)).collect::<Result<_, _>>()?
            }
        };
        let (rate, channels) = (spec.sample_rate, spec.channels);
        let mut on_data = make(rate, channels);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            log::info!("test take: playing {rate} Hz x{channels}, sample 0 at {} ms", wall.as_millis());
            let per_chunk = CHUNK * channels as usize;
            for (n, chunk) in samples.chunks(per_chunk).enumerate() {
                // A microphone hands over a buffer once it is full: wait for the chunk's last frame.
                let due = Duration::from_secs_f64(((n + 1) * CHUNK) as f64 / rate as f64);
                if let Some(wait) = due.checked_sub(start.elapsed()) {
                    std::thread::sleep(wait);
                }
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                on_data(chunk);
            }
            // Then the room's silence, until the take ends.
            let quiet = vec![0.0001f32; per_chunk];
            while !stopped.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs_f64(CHUNK as f64 / rate as f64));
                on_data(&quiet);
            }
        });
        Ok((Playing(stop), rate, channels))
    }
}

/// Opens the default microphone and calls `on_data` with its samples as f32, interleaved at the
/// device's own rate and channel count, which are returned alongside the running stream.
#[cfg(target_os = "macos")]
pub fn open_input(
    on_data: impl FnMut(&[f32]) + Send + 'static,
) -> Result<(cpal::Stream, u32, u16)> {
    open_input_with(move |_, _| on_data)
}

/// Like `open_input`, but builds the callback once the device's rate and channel count are known.
fn open_input_with<F: FnMut(&[f32]) + Send + 'static>(
    make: impl FnOnce(u32, u16) -> F,
) -> Result<(cpal::Stream, u32, u16)> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("no default input device (is a microphone connected and allowed?)")?;
    let config = device
        .default_input_config()
        .context("querying default input config")?;
    log::info!(
        "recording from '{}' at {} Hz, {} ch, {:?}",
        device.description().map(|d| d.name().to_string()).unwrap_or_default(),
        config.sample_rate(),
        config.channels(),
        config.sample_format()
    );
    let rate = config.sample_rate();
    let channels = config.channels();
    let mut on_data = make(rate, channels);

    let err_fn = |e| log::error!("audio stream error: {e}");
    let stream_config: cpal::StreamConfig = config.into();
    let mut scratch = Vec::<f32>::new();
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            stream_config,
            move |data: &[f32], _| on_data(data),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            stream_config,
            move |data: &[i16], _| {
                scratch.clear();
                scratch.extend(data.iter().map(|s| *s as f32 / i16::MAX as f32));
                on_data(&scratch)
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_input_stream(
            stream_config,
            move |data: &[u16], _| {
                scratch.clear();
                scratch.extend(data.iter().map(|s| (*s as f32 - 32768.0) / 32768.0));
                on_data(&scratch)
            },
            err_fn,
            None,
        )?,
        other => return Err(anyhow!("unsupported sample format {other:?}")),
    };
    stream.play().context("starting input stream")?;
    Ok((stream, rate, channels))
}

/// Whether a usable input device exists. On Windows a blocked microphone privacy setting shows up
/// here, since the device cannot be opened for capture.
#[cfg(not(target_os = "macos"))]
pub fn input_device_available() -> bool {
    let host = cpal::default_host();
    match host.default_input_device() {
        Some(d) => d.default_input_config().is_ok(),
        None => false,
    }
}

/// A WAV of near-silence, used to validate speech-to-text credentials without a microphone.
pub fn silent_wav(seconds: f32) -> Result<Vec<u8>> {
    let n = (TARGET_RATE as f32 * seconds) as usize;
    let samples: Vec<f32> = (0..n).map(|i| if i % 97 == 0 { 0.002 } else { 0.0 }).collect();
    encode_wav(&samples, TARGET_RATE, 1)
}

/// Downmixes interleaved samples to mono and resamples them to 16 kHz (linear).
pub fn to_mono_16k(samples: &[f32], rate: u32, channels: u16) -> Vec<f32> {
    let ch = channels.max(1) as usize;
    let mono: Vec<f32> = samples
        .chunks(ch)
        .map(|frame| frame.iter().sum::<f32>() / ch as f32)
        .collect();
    if rate == TARGET_RATE {
        return mono;
    }
    let ratio = rate as f64 / TARGET_RATE as f64;
    let out_len = (mono.len() as f64 / ratio) as usize;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let idx = pos as usize;
            let frac = (pos - idx as f64) as f32;
            let a = mono.get(idx).copied().unwrap_or(0.0);
            let b = mono.get(idx + 1).copied().unwrap_or(a);
            a + (b - a) * frac
        })
        .collect()
}

/// Downmixes to mono, resamples to 16 kHz (linear), writes 16-bit PCM WAV.
fn encode_wav(samples: &[f32], rate: u32, channels: u16) -> Result<Vec<u8>> {
    let resampled = to_mono_16k(samples, rate, channels);
    // Too short, or nothing but silence (also what macOS delivers when the mic is not allowed):
    // return an empty WAV so the caller can skip quietly instead of showing an error.
    let peak = resampled.iter().fold(0f32, |m, s| m.max(s.abs()));
    if resampled.len() < TARGET_RATE as usize / 4 || peak < 0.0005 {
        log::info!("skipping take: {} samples, peak {peak:.4}", resampled.len());
        return Ok(Vec::new());
    }
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TARGET_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut w = hound::WavWriter::new(&mut cursor, spec)?;
        for s in resampled {
            w.write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)?;
        }
        w.finalize()?;
    }
    Ok(cursor.into_inner())
}
