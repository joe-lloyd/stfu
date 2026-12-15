//! Speech to text inside stfu, on this machine: no server, no key, no rate limit.
//!
//! The model is downloaded once (checked against its SHA-256). It loads in about 25 ms, so it is
//! loaded when the hotkey goes down, while you speak, and freed after `IDLE` without a take. Its
//! weights are memory-mapped from the file, so even while loaded it costs little memory the OS
//! cannot take back (20 MB loaded, 126 MB after a 64 s take on macOS). Every take runs on the CPU,
//! on every platform: Metal hangs model loads on Intel Macs with AMD graphics, and the CPU is
//! already far faster than real time (see `MODEL`).

use crate::config::Config;
use crate::models::ModelFile;
use anyhow::{anyhow, bail, Context, Result};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

/// Cohere Transcribe 2.0 nano (456M parameters, 14 languages) in transcribe.cpp's GGUF format at
/// 8 bits. Picked on 100 real dictations against Groq's whisper-large-v3-turbo: 3.7% of words
/// differ, against 4.0% for Parakeet TDT 0.6B v2 (730 MB), 4.6% for Parakeet 0.6B v3, 5.1% for
/// Parakeet 110M, 8.6% for Moonshine streaming small and 11.7% for Granite speech 5.0 470M. Its
/// clean style leaves out ums, repetitions and false starts: none in those 100 takes, where
/// Parakeet 0.6B v2 wrote 83. Median 0.2 s a take on an M5 Pro's CPU, 0.9 s for the slowest 5%.
pub const MODEL: ModelFile = ModelFile {
    name: "Cohere Transcribe 2.0 nano",
    file: "cohere-transcribe-2.0-nano-Q8_0.gguf",
    // Pinned to a commit so the checksum below cannot go stale.
    url: "https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/resolve/e964315c3683c5c767418452ccce0819f455ac11/cohere-transcribe-2.0-nano-Q8_0.gguf",
    sha256: "2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89",
    bytes: 527_797_280,
};

/// How long the model stays loaded after a take.
const IDLE: Duration = Duration::from_secs(10 * 60);

/// Below this peak (-60 dBFS) a take is digital silence: a muted or disconnected microphone. The
/// model answers that with an invented sentence, so it is not asked. The quietest real take in the
/// history, a tap with nothing said, still peaked at 0.005.
const SILENT: f32 = 0.001;

/// What `transcribe` hands back, beside the text, for the history.
pub struct Heard {
    pub text: String,
    pub response: serde_json::Value,
}

struct Engine {
    session: transcribe_cpp::Session,
    backend: String,
    /// Language codes the model knows; empty when it does not say.
    languages: Vec<String>,
    /// The model can work out the language itself, for a profile set to auto-detect.
    detects: bool,
    /// The model takes the dictionary's words as a vocabulary to listen for.
    vocabulary: bool,
    /// The model can leave out ums, repetitions and false starts.
    clean: bool,
    used: Instant,
}

impl Engine {
    fn load() -> Result<Self> {
        let path = MODEL.path()?;
        if !path.exists() {
            bail!("{} is not downloaded yet", MODEL.name);
        }
        transcribe_cpp::init_logging();
        let started = Instant::now();
        let options = transcribe_cpp::ModelOptions { backend: transcribe_cpp::Backend::Cpu, ..Default::default() };
        let model = transcribe_cpp::Model::load_with(&path, &options).context("loading the speech model")?;
        let session = model
            .session_with(&transcribe_cpp::SessionOptions { n_threads: threads(), ..Default::default() })
            .context("starting the speech model")?;
        let caps = model.capabilities().ok();
        use transcribe_cpp::Feature;
        let engine = Engine {
            session,
            backend: model.backend(),
            languages: caps.as_ref().map(|c| c.languages.clone()).unwrap_or_default(),
            detects: caps.as_ref().is_some_and(|c| c.supports_language_detect),
            vocabulary: model.supports(Feature::Vocabulary),
            clean: model.supports(Feature::TranscriptStyle),
            used: Instant::now(),
        };
        log::info!("local speech model loaded in {:?}: {} on {}", started.elapsed(), MODEL.file, engine.backend);
        Ok(engine)
    }

    fn refuses(&self, language: &str) -> Option<String> {
        refusal(&self.languages, self.detects, language)
    }
}

/// Why a model knowing `languages` cannot take a take in `language` (empty: auto-detect), if it
/// cannot. Such a take goes to the profile's speech-to-text instead.
fn refusal(languages: &[String], detects: bool, language: &str) -> Option<String> {
    if language.is_empty() {
        let guesses = detects || languages.len() <= 1;
        return (!guesses).then(|| format!("{} cannot detect the language; pick one", MODEL.name));
    }
    let known = languages.is_empty() || languages.iter().any(|l| l == language);
    (!known).then(|| format!("{} does not know the language {language:?}", MODEL.name))
}

/// On Apple silicon the performance cores and two more. Measured on an M5 Pro (6 performance, 12
/// efficiency cores): 8 threads beat 6, 10 were no better, and 12 or more were slower. Elsewhere
/// half the logical cores, at most 8: the physical cores of a PC with two threads per core, which
/// is what ggml runs best on.
fn threads() -> i32 {
    let all = std::thread::available_parallelism().map_or(4, |n| n.get());
    #[cfg(target_os = "macos")]
    if let Some(n) = sysctl_u32("hw.perflevel0.physicalcpu").filter(|n| *n > 0) {
        return (n as usize + 2).min(all) as i32;
    }
    (all / 2).clamp(1, 8) as i32
}

#[cfg(target_os = "macos")]
fn sysctl_u32(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut value: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *mut std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }
    let rc = unsafe {
        sysctlbyname(name.as_ptr(), (&mut value as *mut u32).cast(), &mut len, std::ptr::null_mut(), 0)
    };
    (rc == 0 && len == std::mem::size_of::<u32>()).then_some(value)
}

/// The loaded model. Locked for a load or a take, never across anything else.
static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn engine() -> std::sync::MutexGuard<'static, Option<Engine>> {
    ENGINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// True once the model file is here, so a take can be transcribed on this machine.
pub fn ready() -> bool {
    cpu_supported() && MODEL.ready()
}

/// Whether this processor has the instructions the speech library was compiled for, so the model
/// can run at all: without them the first take would end the app with an illegal instruction.
/// Windows and Linux builds use the AVX2 tier (AVX2, FMA, F16C, BMI2: Intel since 2013, AMD since
/// 2015), set by `TRANSCRIBE_CMAKE_ARGS` in the workflows; an older PC keeps the profile's
/// speech-to-text. Every Intel Mac that runs macOS 12 has what the macOS build needs.
pub fn cpu_supported() -> bool {
    #[cfg(all(target_arch = "x86_64", not(target_os = "macos")))]
    {
        is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("fma")
            && is_x86_feature_detected!("f16c")
            && is_x86_feature_detected!("bmi2")
    }
    #[cfg(not(all(target_arch = "x86_64", not(target_os = "macos"))))]
    true
}

/// Loads the model in the background if it is here and not loaded yet: called when the hotkey
/// goes down, so it is loaded by the time the take is.
pub fn preload() {
    if !ready() {
        return;
    }
    // Never waits: this runs on the take's thread, and a held lock means a take or a load has
    // the model already.
    match ENGINE.try_lock() {
        Ok(slot) if slot.is_some() => return,
        Err(std::sync::TryLockError::WouldBlock) => return,
        _ => {}
    }
    let _ = std::thread::Builder::new().name("local-stt-load".into()).spawn(|| {
        let mut slot = engine();
        if slot.is_none() {
            match Engine::load() {
                Ok(e) => *slot = Some(e),
                Err(e) => log::warn!("could not load the local speech model: {e:#}"),
            }
        }
    });
    unload_when_idle();
}

/// Frees the model's memory, when speech to text no longer runs here.
pub fn unload() {
    if engine().take().is_some() {
        log::info!("local speech model unloaded");
    }
}

/// Starts, once, the thread that frees the model after `IDLE` without a take.
fn unload_when_idle() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("local-stt-idle".into()).spawn(|| loop {
            std::thread::sleep(Duration::from_secs(60));
            let mut slot = engine();
            if slot.as_ref().is_some_and(|e| e.used.elapsed() >= IDLE) {
                *slot = None;
                log::info!("local speech model unloaded after {} idle minutes", IDLE.as_secs() / 60);
            }
        });
    });
}

/// Transcribes a recorder WAV. Blocking: a 10 s take is a fifth of a second of CPU.
pub fn transcribe(wav: &[u8], cfg: &Config) -> Result<Heard> {
    if !cpu_supported() {
        bail!("this processor lacks AVX2, which {} needs", MODEL.name);
    }
    let pcm = wav_to_pcm(wav)?;
    if pcm.iter().all(|s| s.abs() < SILENT) {
        log::info!("the take is digital silence, nothing to transcribe");
        let response = serde_json::json!({"text": "", "model": MODEL.file, "skipped": "digital silence"});
        return Ok(Heard { text: String::new(), response });
    }
    let language = cfg.stt().language.trim().to_ascii_lowercase();
    let mut slot = engine();
    if slot.is_none() {
        *slot = Some(Engine::load()?);
        unload_when_idle();
    }
    let engine = slot.as_mut().expect("loaded above");
    engine.used = Instant::now();
    if let Some(why) = engine.refuses(&language) {
        bail!(why);
    }
    let options = transcribe_cpp::RunOptions {
        // A model with one language has nothing to choose; one with several is told, not left
        // to guess (see `default_language` in config.rs).
        language: (engine.languages.len() > 1 && !language.is_empty()).then(|| language.clone()),
        vocabulary: if engine.vocabulary { crate::dictionary::vocabulary(&cfg.dictionary) } else { Vec::new() },
        // The transcript is pasted as it is whenever clean-up is off or fails, so it should read
        // like writing. Clean-up takes out fillers anyway when it runs.
        transcript_style: if engine.clean {
            transcribe_cpp::TranscriptStyle::Clean
        } else {
            transcribe_cpp::TranscriptStyle::Default
        },
        ..Default::default()
    };
    let started = Instant::now();
    let result = engine.session.run(&pcm, &options).map_err(|e| anyhow!("{} failed: {e}", MODEL.name))?;
    let text = result.text.trim().to_string();
    let response = serde_json::json!({
        "text": text,
        "model": MODEL.file,
        "backend": engine.backend,
        "audio_ms": pcm.len() / 16,
        "run_ms": started.elapsed().as_millis() as u64,
    });
    Ok(Heard { text, response })
}

/// PCM samples at 16 kHz mono in [-1, 1] from a WAV, which is what every model takes. The
/// recorder writes 16-bit PCM; any other integer or float WAV is read too.
pub fn wav_to_pcm(wav: &[u8]) -> Result<Vec<f32>> {
    let mut reader = hound::WavReader::new(std::io::Cursor::new(wav)).context("reading the recording")?;
    let spec = reader.spec();
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            reader.samples::<i32>().map(|s| s.map(|s| s as f32 / scale)).collect::<Result<_, _>>()?
        }
    };
    Ok(crate::audio::to_mono_16k(&samples, spec.sample_rate, spec.channels))
}

/// When the last download failed, so a broken network is not retried on every take.
static LAST_FAILURE: Mutex<Option<Instant>> = Mutex::new(None);
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

#[derive(serde::Serialize, Clone)]
struct Progress {
    done: u64,
    total: u64,
}

/// Fetches the model in the background if speech to text should run here and it is missing.
/// Settings hears `local-stt-progress` about four times a second and `local-stt-changed` when it
/// ends. Cheap to call on every take.
pub fn ensure_model(app: &AppHandle, cfg: &Config) {
    if !cfg.local_stt.wanted() || !cpu_supported() || ready() {
        return;
    }
    if MODEL.downloading() || LAST_FAILURE.lock().unwrap().is_some_and(|t| t.elapsed() < RETRY_AFTER) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        log::info!("downloading the local speech model: {} ({} MB)", MODEL.name, MODEL.mb());
        let started = Instant::now();
        let mut last = Instant::now();
        let progress_app = app.clone();
        let result = MODEL
            .download(move |done, total| {
                if last.elapsed().as_millis() >= 250 || done == total {
                    last = Instant::now();
                    let _ = progress_app.emit_to(crate::SETTINGS, "local-stt-progress", Progress { done, total });
                }
            })
            .await;
        match result {
            Ok(()) => {
                log::info!("local speech model ready after {:?}", started.elapsed());
                *LAST_FAILURE.lock().unwrap() = None;
            }
            Err(e) => {
                log::warn!("could not download the local speech model: {e:#}");
                *LAST_FAILURE.lock().unwrap() = Some(Instant::now());
            }
        }
        let _ = app.emit_to(crate::SETTINGS, "local-stt-changed", ());
    });
}

/// Downloads the model now, for the Settings button: unlike `ensure_model` it waits, reports the
/// error, and ignores an earlier failure.
pub async fn download(app: &AppHandle) -> Result<()> {
    let mut last = Instant::now();
    let progress_app = app.clone();
    MODEL
        .download(move |done, total| {
            if last.elapsed().as_millis() >= 250 || done == total {
                last = Instant::now();
                let _ = progress_app.emit_to(crate::SETTINGS, "local-stt-progress", Progress { done, total });
            }
        })
        .await?;
    *LAST_FAILURE.lock().unwrap() = None;
    Ok(())
}

/// Deletes the model file, unloading it first.
pub fn delete() -> Result<()> {
    unload();
    MODEL.delete()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refuses(languages: &[&str], detects: bool, language: &str) -> bool {
        let languages: Vec<String> = languages.iter().map(|l| l.to_string()).collect();
        refusal(&languages, detects, language).is_some()
    }

    #[test]
    fn a_language_the_model_does_not_know_goes_to_the_server() {
        assert!(!refuses(&["en", "nl"], false, "nl"));
        assert!(refuses(&["en", "nl"], false, "sv"));
        assert!(!refuses(&[], false, "sv"), "a model without a list is trusted");
    }

    #[test]
    fn auto_detect_needs_a_model_that_detects() {
        assert!(refuses(&["en", "nl"], false, ""));
        assert!(!refuses(&["en", "nl"], true, ""));
        assert!(!refuses(&["en"], false, ""), "a one-language model has nothing to detect");
    }

    #[test]
    fn a_recorder_wav_becomes_16k_mono_samples() {
        let wav = crate::audio::silent_wav(0.5).unwrap();
        let pcm = wav_to_pcm(&wav).unwrap();
        assert_eq!(pcm.len(), 8000);
        assert!(pcm.iter().all(|s| s.abs() < 0.01), "near silence, as written");
    }

    #[test]
    fn digital_silence_is_never_sent_to_the_model() {
        let spec = hound::WavSpec { channels: 1, sample_rate: 16_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut out = std::io::Cursor::new(Vec::new());
        let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
        for _ in 0..16_000 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
        // Answered before the model is loaded, so this holds whether or not it is downloaded.
        let heard = transcribe(out.get_ref(), &Config::default()).unwrap();
        assert_eq!(heard.text, "");
    }

    #[test]
    fn a_stereo_44k_wav_is_converted_too() {
        let spec = hound::WavSpec { channels: 2, sample_rate: 44_100, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut out = std::io::Cursor::new(Vec::new());
        let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
        for _ in 0..44_100 {
            w.write_sample(i16::MAX / 2).unwrap();
            w.write_sample(i16::MAX / 2).unwrap();
        }
        w.finalize().unwrap();
        let pcm = wav_to_pcm(out.get_ref()).unwrap();
        assert!((pcm.len() as i64 - 16_000).abs() <= 2, "{}", pcm.len());
        assert!((pcm[8000] - 0.5).abs() < 0.01, "{}", pcm[8000]);
    }

    /// Downloads the real model into the app's folder (point HOME at a copy to keep it apart):
    /// `cargo test -- --ignored downloads_the_dictation_model`.
    #[test]
    #[ignore]
    fn downloads_the_dictation_model() {
        let _ = MODEL.delete();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(MODEL.download(|_, _| {})).unwrap();
        assert!(ready());
        assert_eq!(crate::models::sha256(&std::fs::read(MODEL.path().unwrap()).unwrap()), MODEL.sha256);
    }

    /// Every CI runner, and any PC since 2015, has what the model was compiled for.
    #[test]
    fn this_processor_can_run_the_model() {
        assert!(cpu_supported());
    }

    #[test]
    fn there_is_always_at_least_one_thread() {
        assert!(threads() >= 1);
    }

    /// Benchmarks a model on real takes and writes one JSON line per take:
    /// `STFU_BENCH_MODEL=m.gguf STFU_BENCH_TAKES=takes.tsv STFU_BENCH_OUT=out.jsonl
    /// cargo test -- --ignored --nocapture bench_model` (transcribe.cpp is always built optimised).
    /// Each line of the TSV is `audio path (wav or flac) \t duration ms \t reference text`.
    #[test]
    #[ignore]
    fn bench_model() {
        use std::io::Write;
        let model_path = std::env::var("STFU_BENCH_MODEL").expect("set STFU_BENCH_MODEL");
        let takes = std::fs::read_to_string(std::env::var("STFU_BENCH_TAKES").expect("set STFU_BENCH_TAKES")).unwrap();
        let mut out = std::fs::File::create(std::env::var("STFU_BENCH_OUT").expect("set STFU_BENCH_OUT")).unwrap();
        let threads: i32 = std::env::var("STFU_BENCH_THREADS").map_or(threads(), |s| s.parse().unwrap());
        let backend = match std::env::var("STFU_BENCH_BACKEND").as_deref() {
            Ok("auto") => transcribe_cpp::Backend::Auto,
            Ok("accel") => transcribe_cpp::Backend::CpuAccel,
            _ => transcribe_cpp::Backend::Cpu,
        };

        transcribe_cpp::init_logging();
        let t = Instant::now();
        let options = transcribe_cpp::ModelOptions { backend, ..Default::default() };
        let model = transcribe_cpp::Model::load_with(&model_path, &options).unwrap();
        let load_ms = t.elapsed().as_millis();
        let caps = model.capabilities().unwrap();
        let mut session = model
            .session_with(&transcribe_cpp::SessionOptions { n_threads: threads, ..Default::default() })
            .unwrap();
        let english = caps.languages.is_empty() || caps.languages.iter().any(|l| l == "en");
        let vocabulary: Vec<String> = std::env::var("STFU_BENCH_VOCAB")
            .map(|v| v.split(',').map(String::from).collect())
            .unwrap_or_default();
        let run = transcribe_cpp::RunOptions {
            language: (caps.languages.len() > 1 && english).then(|| "en".to_string()),
            vocabulary,
            ..Default::default()
        };
        use transcribe_cpp::Feature;
        println!(
            "{model_path}: arch {} variant {} backend {}, {threads} threads, load {load_ms} ms, {} languages, \
             max audio {} ms, vocabulary {}, pnc {}, itn {}",
            model.arch(),
            model.variant(),
            model.backend(),
            caps.languages.len(),
            caps.max_audio_ms,
            model.supports(Feature::Vocabulary),
            model.supports(Feature::Pnc),
            model.supports(Feature::Itn),
        );
        // One warm-up run so the first take's time is not the graph build.
        let _ = session.run(&vec![0.0; 16_000], &run);
        for line in takes.lines() {
            let mut parts = line.splitn(3, '\t');
            let (path, _ms, reference) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap_or(""));
            let bytes = std::fs::read(path).unwrap();
            let wav = if path.ends_with(".flac") { crate::flac::decode_to_wav(&bytes).unwrap() } else { bytes };
            let pcm = wav_to_pcm(&wav).unwrap();
            let t = Instant::now();
            let result = session.run(&pcm, &run);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            let (text, error) = match result {
                Ok(r) => (r.text.trim().to_string(), String::new()),
                Err(e) => (String::new(), e.to_string()),
            };
            let row = serde_json::json!({
                "model": model_path, "path": path, "audio_ms": pcm.len() as f64 / 16.0,
                "ms": ms, "text": text, "error": error, "reference": reference, "load_ms": load_ms,
            });
            writeln!(out, "{row}").unwrap();
        }
    }
}
